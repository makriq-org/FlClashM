package compile

import (
	"context"
	"embed"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"strconv"
	"strings"
)

//go:embed resolvers/*.list
var bundledResolverLists embed.FS

const (
	stormSystemDNS          = "# @flclashm:system-dns"
	soarSystemDNS           = "@flclashm-system-dns@"
	maxResolverHosts        = 65536
	soarDirectResolverLimit = 16
)

var builtinResolverFiles = map[string]string{
	"global": "resolvers/global.list",
	"ru":     "resolvers/ru.list",
	"ir":     "resolvers/ir.list",
	"cn":     "resolvers/cn.list",
}

type resolver struct {
	ip   netip.Addr
	port uint16
}

func (r resolver) line() string {
	if r.port == 53 {
		return r.ip.String()
	}
	return net.JoinHostPort(r.ip.String(), strconv.Itoa(int(r.port)))
}

func (r resolver) addrPort() string {
	return net.JoinHostPort(r.ip.String(), strconv.Itoa(int(r.port)))
}

type resolverSourceKind int

const (
	resolverSourceSystem resolverSourceKind = iota
	resolverSourceLiteral
	resolverSourceBuiltin
	resolverSourceRemote
)

type resolverSource struct {
	kind    resolverSourceKind
	entries []resolver
}

func parseBuiltinResolverList(spec string) ([]resolver, bool, error) {
	lower := strings.ToLower(strings.TrimSpace(spec))
	name, ok := strings.CutPrefix(lower, "builtin:")
	if !ok {
		return nil, false, nil
	}
	file, exists := builtinResolverFiles[strings.TrimSpace(name)]
	if !exists {
		return nil, true, fmt.Errorf("unknown builtin resolver list %q", spec)
	}
	body, err := bundledResolverLists.ReadFile(file)
	if err != nil {
		return nil, true, err
	}
	entries := parseResolverTextList(string(body), maxResolverHosts)
	if len(entries) == 0 {
		return nil, true, fmt.Errorf("builtin resolver list %q is empty", spec)
	}
	return entries, true, nil
}

func parseResolverTextList(body string, capLimit int) []resolver {
	entries := []resolver{}
	for _, line := range strings.Split(body, "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		parsed, err := expandResolverLiteral(line)
		if err != nil {
			continue
		}
		remaining := capLimit - len(entries)
		if remaining <= 0 {
			break
		}
		if len(parsed) > remaining {
			parsed = parsed[:remaining]
		}
		entries = append(entries, parsed...)
		if len(entries) >= capLimit {
			break
		}
	}
	return entries
}

func expandResolverLiteral(value string) ([]resolver, error) {
	value = strings.TrimSpace(value)
	port := uint16(53)
	target := value
	parse := func(s string) (netip.Prefix, error) {
		if p, err := netip.ParsePrefix(s); err == nil {
			return p, nil
		}
		if a, err := netip.ParseAddr(s); err == nil && a.Zone() == "" {
			return netip.PrefixFrom(a, a.BitLen()), nil
		}
		return netip.Prefix{}, errors.New("not an address or prefix")
	}
	prefix, err := parse(target)
	if err != nil {
		host, p, e := net.SplitHostPort(value)
		if e != nil {
			if strings.Count(value, ":") == 1 {
				host, p, _ = strings.Cut(value, ":")
			} else {
				return nil, err
			}
		}
		n, e := strconv.Atoi(p)
		if e != nil || n < 1 || n > 65535 {
			return nil, errors.New("invalid resolver port")
		}
		port = uint16(n)
		prefix, err = parse(host)
		if err != nil {
			return nil, err
		}
	}
	if prefix.Addr().Zone() != "" {
		return nil, errors.New("resolver zone is unsupported")
	}
	hostBits := prefix.Addr().BitLen() - prefix.Bits()
	if hostBits > 16 {
		return nil, errors.New("resolver prefix exceeds host limit")
	}
	count := 1 << hostBits
	current := prefix.Masked().Addr()
	if prefix.Addr().Is4() && hostBits > 1 {
		count -= 2
		current = current.Next()
	} else if prefix.Addr().Is6() && hostBits > 1 {
		count--
		current = current.Next()
	}
	entries := make([]resolver, 0, count)
	for range count {
		entries = append(entries, resolver{current.Unmap(), port})
		current = current.Next()
	}
	return entries, nil
}

func (e *ExternalCompiler) parseResolverSources(ctx context.Context, kind string, value any) ([]resolverSource, bool, bool, error) {
	var values []any
	if value == nil {
		values = []any{"system"}
	} else {
		values = list(value)
		if len(values) == 0 {
			return nil, false, false, errors.New("resolvers must not be empty")
		}
	}
	sources := make([]resolverSource, 0, len(values))
	hasSystem := false
	hasBuiltin := false
	for _, v := range values {
		if err := ctx.Err(); err != nil {
			return nil, false, false, err
		}
		s, ok := v.(string)
		if !ok || strings.TrimSpace(s) == "" {
			return nil, false, false, errors.New("resolver sources require nonempty strings")
		}
		s = strings.TrimSpace(s)
		if strings.EqualFold(s, "system") {
			hasSystem = true
			sources = append(sources, resolverSource{kind: resolverSourceSystem})
			continue
		}
		if entries, isBuiltin, err := parseBuiltinResolverList(s); isBuiltin {
			if err != nil {
				return nil, false, false, err
			}
			hasBuiltin = true
			sources = append(sources, resolverSource{kind: resolverSourceBuiltin, entries: entries})
			continue
		}
		if strings.Contains(s, "://") || strings.HasPrefix(strings.ToLower(s), "http") {
			if err := publicListURL(s); err != nil {
				return nil, false, false, err
			}
			entries := []resolver{}
			if e.Lists != nil {
				body, err := e.Lists.Read(ctx, kind, s)
				if err != nil && ctx.Err() != nil {
					return nil, false, false, ctx.Err()
				}
				if err == nil {
					entries = parseResolverTextList(body, maxResolverHosts)
				}
			}
			sources = append(sources, resolverSource{kind: resolverSourceRemote, entries: entries})
			continue
		}
		entries, err := expandResolverLiteral(s)
		if err != nil {
			return nil, false, false, fmt.Errorf("resolver %q: %w", s, err)
		}
		sources = append(sources, resolverSource{kind: resolverSourceLiteral, entries: entries})
	}
	return sources, hasSystem, hasBuiltin, nil
}

func (e *ExternalCompiler) stormResolverLines(ctx context.Context, value any) ([]string, error) {
	sources, hasSystem, _, err := e.parseResolverSources(ctx, "stormdns", value)
	if err != nil {
		return nil, err
	}
	limit := maxResolverHosts
	if hasSystem {
		limit -= 16
	}
	lines := []string{}
	seen := map[netip.Addr]bool{}
	marked := false
	for _, src := range sources {
		if src.kind == resolverSourceSystem {
			if !marked {
				lines = append(lines, stormSystemDNS)
				marked = true
			}
			continue
		}
		for _, entry := range src.entries {
			if len(seen) >= limit {
				break
			}
			if !seen[entry.ip] {
				seen[entry.ip] = true
				lines = append(lines, entry.line())
			}
		}
	}
	if len(lines) == 0 {
		return nil, errors.New("StormDNS resolved no resolvers")
	}
	return lines, nil
}

type soarResolverPlan struct {
	Direct     []string
	Candidates []string
	Discover   bool
	HasSystem  bool
}

func (e *ExternalCompiler) soarResolvers(ctx context.Context, value any) (soarResolverPlan, error) {
	sources, hasSystem, hasBuiltin, err := e.parseResolverSources(ctx, "soar", value)
	if err != nil {
		return soarResolverPlan{}, err
	}
	limit := maxResolverHosts
	if hasSystem {
		limit -= 16
	}

	// Deduplicate all static entries in source order while keeping source metadata.
	type taggedEntry struct {
		kind resolverSourceKind
		addr string
		bulk bool
	}
	seen := map[netip.Addr]bool{}
	ordered := []taggedEntry{}
	totalStatic := 0
	for _, src := range sources {
		if src.kind == resolverSourceSystem {
			continue
		}
		bulk := src.kind == resolverSourceBuiltin || len(src.entries) > soarDirectResolverLimit
		for _, entry := range src.entries {
			if len(seen) >= limit {
				break
			}
			if !seen[entry.ip] {
				seen[entry.ip] = true
				totalStatic++
				ordered = append(ordered, taggedEntry{
					kind: src.kind,
					addr: entry.addrPort(),
					bulk: bulk,
				})
			}
		}
	}
	if !hasSystem && totalStatic == 0 {
		return soarResolverPlan{}, errors.New("Soar resolved no resolvers")
	}

	// Small explicit lists (<= 16 static entries, no builtin lists) stay strictly
	// direct without enabling Discovery. Larger pools (CIDR, remote lists, >16 IPs)
	// or builtin lists enable Discovery so Soar vets candidates in batches of 16.
	discover := hasBuiltin || totalStatic > soarDirectResolverLimit
	direct := []string{}
	candidates := []string{}
	markedSystem := false
	directStaticCount := 0

	// Preserve source order for system vs explicit direct entries.
	for _, src := range sources {
		if src.kind == resolverSourceSystem {
			if !markedSystem {
				direct = append(direct, soarSystemDNS)
				markedSystem = true
			}
		}
	}

	if !discover {
		for _, item := range ordered {
			direct = append(direct, item.addr)
		}
		return soarResolverPlan{
			Direct:    direct,
			Discover:  false,
			HasSystem: hasSystem,
		}, nil
	}

	for _, item := range ordered {
		if !item.bulk && item.kind == resolverSourceLiteral && directStaticCount < soarDirectResolverLimit {
			direct = append(direct, item.addr)
			directStaticCount++
		} else {
			candidates = append(candidates, item.addr)
		}
	}

	return soarResolverPlan{
		Direct:     direct,
		Candidates: candidates,
		Discover:   true,
		HasSystem:  hasSystem,
	}, nil
}
