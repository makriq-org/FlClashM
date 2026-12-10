package transport

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

const (
	soarSystemDNSMarker     = "@flclashm-system-dns@"
	soarDirectResolverLimit = 16
	soarMaxCachedNetworks   = 8
)

func (a *ProcessAdapter) renderSoarDNS(directory string, dns []string) error {
	raw, err := os.ReadFile(filepath.Join(directory, "config.template.json"))
	if err != nil {
		return err
	}
	native := map[string]any{}
	if json.Unmarshal(raw, &native) != nil {
		return errors.New("invalid soar artifact")
	}

	rawResolvers := stringSlice(native["resolvers"])
	rawCandidates := stringSlice(native["candidates"])
	discover, _ := native["discover"].(bool)

	seenIP := map[netip.Addr]bool{}
	direct := []string{}
	candidates := []string{}
	addUnique := func(dst *[]string, addr string) {
		ap, parseErr := netip.ParseAddrPort(strings.TrimSpace(addr))
		if parseErr != nil {
			return
		}
		ip := ap.Addr().Unmap()
		if seenIP[ip] {
			return
		}
		seenIP[ip] = true
		*dst = append(*dst, netip.AddrPortFrom(ip, ap.Port()).String())
	}

	hasSystem := false
	for _, entry := range rawResolvers {
		if entry == soarSystemDNSMarker {
			hasSystem = true
			for _, ip := range dns {
				addUnique(&direct, net.JoinHostPort(ip, "53"))
			}
			continue
		}
		addUnique(&direct, entry)
	}
	for _, entry := range rawCandidates {
		addUnique(&candidates, entry)
	}

	if hasSystem && len(dns) == 0 && len(direct) == 0 && len(candidates) == 0 {
		return errors.New("physical DNS is unavailable")
	}
	if len(direct) == 0 && len(candidates) == 0 {
		return errors.New("Soar resolved no resolvers")
	}

	if len(direct) > soarDirectResolverLimit {
		overflow := append([]string(nil), direct[soarDirectResolverLimit:]...)
		direct = direct[:soarDirectResolverLimit]
		candidates = append(overflow, candidates...)
		discover = true
	}

	native["resolvers"] = direct
	native["candidates"] = candidates
	native["discover"] = discover

	if discover {
		cacheKey := soarCacheKey(native, direct, candidates)
		cacheRoot := filepath.Join(directory, "cache")
		cacheDir := filepath.Join(cacheRoot, cacheKey)
		if err := os.MkdirAll(cacheDir, 0700); err != nil {
			return err
		}
		pruneSoarCacheDirs(cacheRoot, cacheKey, soarMaxCachedNetworks)
		native["cache_path"] = filepath.Join(cacheDir, "resolvers.json")
	} else {
		delete(native, "cache_path")
	}

	rendered, err := json.Marshal(native)
	if err != nil {
		return err
	}
	return writePrivate(filepath.Join(directory, "config.json"), rendered)
}

func stringSlice(value any) []string {
	items, ok := value.([]any)
	if !ok {
		return nil
	}
	out := make([]string, 0, len(items))
	for _, item := range items {
		if s, ok := item.(string); ok && strings.TrimSpace(s) != "" {
			out = append(out, strings.TrimSpace(s))
		}
	}
	return out
}

func soarCacheKey(native map[string]any, direct, candidates []string) string {
	payload, _ := json.Marshal(struct {
		Zone       any      `json:"zone"`
		Pubkey     any      `json:"pubkey"`
		TCP        any      `json:"tcp"`
		Direct     []string `json:"direct"`
		Candidates []string `json:"candidates"`
	}{
		Zone:       native["zone"],
		Pubkey:     native["pubkey"],
		TCP:        native["tcp"],
		Direct:     direct,
		Candidates: candidates,
	})
	sum := sha256.Sum256(payload)
	return hex.EncodeToString(sum[:])[:16]
}

func pruneSoarCacheDirs(cacheRoot, keep string, maxKeep int) {
	entries, err := os.ReadDir(cacheRoot)
	if err != nil || len(entries) <= maxKeep {
		return
	}
	type dirInfo struct {
		name string
		mod  int64
	}
	var dirs []dirInfo
	for _, entry := range entries {
		if !entry.IsDir() || entry.Name() == keep {
			continue
		}
		info, err := entry.Info()
		if err != nil {
			continue
		}
		dirs = append(dirs, dirInfo{name: entry.Name(), mod: info.ModTime().UnixNano()})
	}
	sort.Slice(dirs, func(i, j int) bool { return dirs[i].mod > dirs[j].mod })
	for i := maxKeep - 1; i < len(dirs); i++ {
		_ = os.RemoveAll(filepath.Join(cacheRoot, dirs[i].name))
	}
}
