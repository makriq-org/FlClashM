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
	bulk    bool
}

func parseBuiltinResolverList(spec string, seen map[netip.Addr]bool, seenPrefixes map[netip.Prefix]bool, limit int) ([]resolver, bool, error) {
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
	entries, rawCount := parseResolverTextList(string(body), seen, seenPrefixes, limit)
	if rawCount == 0 {
		return nil, true, fmt.Errorf("builtin resolver list %q is empty", spec)
	}
	return entries, true, nil
}

func parseResolverTextList(body string, seen map[netip.Addr]bool, seenPrefixes map[netip.Prefix]bool, limit int) ([]resolver, int) {
	entries := []resolver{}
	rawCount := 0
	for _, line := range strings.Split(body, "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		parsed, count, err := expandResolverLiteralBounded(line, seen, seenPrefixes, limit)
		if err != nil {
			continue
		}
		rawCount += count
		if len(parsed) > 0 {
			entries = append(entries, parsed...)
		}
		if len(seen) >= limit {
			break
		}
	}
	return entries, rawCount
}

func expandResolverLiteral(value string) ([]resolver, error) {
	entries, _, err := expandResolverLiteralBounded(value, map[netip.Addr]bool{}, nil, maxResolverHosts)
	return entries, err
}

func expandResolverLiteralBounded(value string, seen map[netip.Addr]bool, seenPrefixes map[netip.Prefix]bool, limit int) ([]resolver, int, error) {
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
				return nil, 0, err
			}
		}
		n, e := strconv.Atoi(p)
		if e != nil || n < 1 || n > 65535 {
			return nil, 0, errors.New("invalid resolver port")
		}
		port = uint16(n)
		prefix, err = parse(host)
		if err != nil {
			return nil, 0, err
		}
	}
	if prefix.Addr().Zone() != "" {
		return nil, 0, errors.New("resolver zone is unsupported")
	}
	hostBits := prefix.Addr().BitLen() - prefix.Bits()
	if hostBits > 16 {
		return nil, 0, errors.New("resolver prefix exceeds host limit")
	}
	count := 1 << hostBits
	masked := prefix.Masked()
	current := masked.Addr()
	if prefix.Addr().Is4() && hostBits > 1 {
		count -= 2
		current = current.Next()
	} else if prefix.Addr().Is6() && hostBits > 1 {
		count--
		current = current.Next()
	}
	if len(seen) >= limit || (seenPrefixes != nil && seenPrefixes[masked]) {
		return nil, count, nil
	}
	alloc := min(count, limit-len(seen))
	entries := make([]resolver, 0, alloc)
	completed := true
	for range count {
		if len(seen) >= limit {
			completed = false
			break
		}
		ip := current.Unmap()
		if !seen[ip] {
			seen[ip] = true
			entries = append(entries, resolver{ip, port})
		}
		current = current.Next()
	}
	if completed && seenPrefixes != nil {
		seenPrefixes[masked] = true
	}
	return entries, count, nil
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
	hasSystem := false
	for _, v := range values {
		if s, ok := v.(string); ok && strings.EqualFold(strings.TrimSpace(s), "system") {
			hasSystem = true
			break
		}
	}
	limit := maxResolverHosts
	if hasSystem {
		limit -= 16
	}
	seen := map[netip.Addr]bool{}
	seenPrefixes := map[netip.Prefix]bool{}
	sources := make([]resolverSource, 0, len(values))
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
			sources = append(sources, resolverSource{kind: resolverSourceSystem})
			continue
		}
		if entries, isBuiltin, err := parseBuiltinResolverList(s, seen, seenPrefixes, limit); isBuiltin {
			if err != nil {
				return nil, false, false, err
			}
			hasBuiltin = true
			sources = append(sources, resolverSource{kind: resolverSourceBuiltin, entries: entries, bulk: true})
			continue
		}
		if strings.Contains(s, "://") || strings.HasPrefix(strings.ToLower(s), "http") {
			if err := publicListURL(s); err != nil {
				return nil, false, false, err
			}
			entries := []resolver{}
			rawCount := 0
			if e.Lists != nil {
				body, err := e.Lists.Read(ctx, kind, s)
				if err != nil && ctx.Err() != nil {
					return nil, false, false, ctx.Err()
				}
				if err == nil {
					entries, rawCount = parseResolverTextList(body, seen, seenPrefixes, limit)
				}
			}
			sources = append(sources, resolverSource{
				kind:    resolverSourceRemote,
				entries: entries,
				bulk:    rawCount > soarDirectResolverLimit,
			})
			continue
		}
		entries, rawCount, err := expandResolverLiteralBounded(s, seen, seenPrefixes, limit)
		if err != nil {
			return nil, false, false, fmt.Errorf("resolver %q: %w", s, err)
		}
		sources = append(sources, resolverSource{
			kind:    resolverSourceLiteral,
			entries: entries,
			bulk:    rawCount > soarDirectResolverLimit,
		})
	}
	return sources, hasSystem, hasBuiltin, nil
}

func (e *ExternalCompiler) stormResolverLines(ctx context.Context, value any) ([]string, error) {
	sources, _, _, err := e.parseResolverSources(ctx, "stormdns", value)
	if err != nil {
		return nil, err
	}
	lines := []string{}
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
			lines = append(lines, entry.line())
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

	totalStatic := 0
	for _, src := range sources {
		if src.kind != resolverSourceSystem {
			totalStatic += len(src.entries)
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
			continue
		}
		if !discover {
			for _, entry := range src.entries {
				direct = append(direct, entry.addrPort())
			}
			continue
		}
		for _, entry := range src.entries {
			if !src.bulk && src.kind == resolverSourceLiteral && directStaticCount < soarDirectResolverLimit {
				direct = append(direct, entry.addrPort())
				directStaticCount++
			} else {
				candidates = append(candidates, entry.addrPort())
			}
		}
	}

	return soarResolverPlan{
		Direct:     direct,
		Candidates: candidates,
		Discover:   discover,
		HasSystem:  hasSystem,
	}, nil
}
