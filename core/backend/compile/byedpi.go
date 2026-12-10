package compile

import (
	"context"
	"errors"
	"net/url"
	"strings"

	"core/backend/netpolicy"
)

const ByeDPIFallback = "-n google.com -Qr -f-204 -s1:5+sm -a1 -As -d1 -s3+s -s5+s -q7 -a1 -As -o2 -f-43 -a1 -As -r5 -Mh -s1:5+s -s3:7+sm -a1"

func (e *ExternalCompiler) buildByeDPI(ctx context.Context, raw Object, node *Node, profileDoH []string) error {
	if _, manual := raw["strategy"]; manual {
		for _, key := range []string{"strategies", "test-urls", "sni", "test-dns"} {
			if _, ok := raw[key]; ok {
				return errors.New("manual strategy cannot be combined with auto-selection options")
			}
		}
		strategy, err := required(raw, "strategy")
		if err != nil {
			return err
		}
		if strings.Contains(strategy, "{sni}") {
			return errors.New("manual strategy cannot use {sni}; specify the hostname directly or use strategies")
		}
		if _, err = CLIArguments(strategy, "args"); err != nil {
			return err
		}
		native := Object{"mode": "manual", "listenHost": node.Host, "listenPort": node.Port, "args": strategy}
		return artifact(node, "config.json", native)
	}

	sources, ok := raw["strategies"]
	if !ok {
		sources = []any{"builtin:byebyeedpi"}
	}
	values, ok := sources.([]any)
	if !ok {
		return errors.New("strategies must be a list")
	}
	strategies := []string{}
	seen := map[string]bool{}
	usedBuiltin := false
	appendStrategy := func(value string) error {
		if _, err := CLIArguments(value, "strategy"); err != nil {
			return err
		}
		if !seen[value] && len(strategies) < 4096 {
			seen[value] = true
			strategies = append(strategies, value)
		}
		return nil
	}
	for _, entry := range values {
		value := text(entry)
		if value == "" || value != strings.TrimSpace(value) {
			return errors.New("strategy source must be a nonempty trimmed string")
		}
		if strings.HasPrefix(value, "builtin:") {
			if value != "builtin:byebyeedpi" {
				return errors.New("unknown bundled strategy list")
			}
			if len(e.BuiltinStrategies) == 0 {
				return errors.New("bundled strategy list is unavailable")
			}
			usedBuiltin = true
			for _, strategy := range e.BuiltinStrategies {
				if err := appendStrategy(strategy); err != nil {
					return err
				}
			}
		} else if strings.HasPrefix(strings.ToLower(value), "https://") {
			if err := publicListURL(value); err != nil {
				return err
			}
			if e.Lists == nil {
				continue
			}
			body, err := e.Lists.Read(ctx, "byedpi", value)
			if err != nil {
				if ctx.Err() != nil {
					return ctx.Err()
				}
				continue
			}
			parsed := []string{}
			for _, line := range strings.Split(body, "\n") {
				line = strings.TrimSpace(line)
				if line == "" || strings.HasPrefix(line, "#") {
					continue
				}
				if _, err := CLIArguments(line, "strategy"); err != nil {
					return err
				}
				parsed = append(parsed, line)
				if len(parsed) >= 4096 {
					break
				}
			}
			for _, strategy := range parsed {
				if err := appendStrategy(strategy); err != nil {
					return err
				}
			}
		} else {
			if err := appendStrategy(value); err != nil {
				return err
			}
		}
	}
	if len(strategies) == 0 {
		return errors.New("auto node resolved an empty strategy list")
	}

	var urls []string
	if _, present := raw["test-urls"]; present {
		var err error
		urls, err = parseByeDPITestURLs(raw["test-urls"])
		if err != nil {
			return err
		}
	} else {
		var err error
		urls, err = parseByeDPITestURLs(defaultByeDPITestURLs)
		if err != nil {
			return err
		}
	}
	sni := "google.com"
	if _, present := raw["sni"]; present {
		var err error
		sni, err = required(raw, "sni")
		if err != nil {
			return err
		}
	}
	if controls(sni) || strings.ContainsAny(sni, "/@: \\") {
		return errors.New("byedpi SNI must be a hostname")
	}
	resolvers, err := parseByeDPITestDNS(raw, profileDoH)
	if err != nil {
		return err
	}
	fallback := ByeDPIFallback
	if !usedBuiltin {
		fallback = strategies[0]
	}
	if _, err := CLIArguments(fallback, "fallbackArgs"); err != nil {
		return err
	}

	native := Object{
		"mode":       "auto",
		"listenHost": node.Host,
		"listenPort": node.Port,
		"strategies": strategies,
		"strategyTest": Object{
			"urls":              urls,
			"sni":               sni,
			"resolver":          resolvers[0],
			"resolvers":         resolvers,
			"timeout":           5,
			"requests":          1,
			"concurrency":       16,
			"min-success-ratio": 1.0,
		},
		"selection": Object{
			"concurrency":        4,
			"foreground-timeout": 0,
			"background":         true,
		},
		"cache": Object{
			"ttl":               604800,
			"recheck-after":     86400,
			"failure-threshold": 2,
			"retry-after":       300,
		},
		"fallbackArgs": fallback,
	}
	return artifact(node, "config.json", native)
}

func parseByeDPITestURLs(value any) ([]string, error) {
	values, ok := value.([]any)
	if !ok {
		return nil, errors.New("test-urls must be a list")
	}
	if len(values) == 0 {
		return nil, errors.New("test-urls must not be empty")
	}
	if len(values) > 32 {
		return nil, errors.New("test-urls must have at most 32 entries")
	}
	result := []string{}
	seen := map[string]bool{}
	appendURL := func(address string) error {
		if !seen[address] {
			if len(result) >= 256 {
				return errors.New("test-urls expands to at most 256 URLs")
			}
			seen[address] = true
			result = append(result, address)
		}
		return nil
	}
	for _, entry := range values {
		raw := text(entry)
		if raw == "" || raw != strings.TrimSpace(raw) {
			return nil, errors.New("test-urls entry must be a nonempty trimmed string")
		}
		if presetName, ok := strings.CutPrefix(raw, "builtin:"); ok {
			presetURLs, found := bundledTestPreset(presetName)
			if !found {
				return nil, errors.New("unknown bundled test-urls preset")
			}
			for _, u := range presetURLs {
				if err := appendURL(u); err != nil {
					return nil, err
				}
			}
			continue
		}
		if err := netpolicy.ValidateURL(raw); err != nil {
			return nil, err
		}
		u, err := url.Parse(raw)
		if err != nil {
			return nil, err
		}
		if err := appendURL(u.String()); err != nil {
			return nil, err
		}
	}
	if len(result) == 0 {
		return nil, errors.New("test-urls must not be empty")
	}
	return result, nil
}

func parseByeDPITestDNS(raw Object, profileDoH []string) ([]string, error) {
	val, present := raw["test-dns"]
	if !present {
		return dedupeResolvers(profileDoH, DefaultByeDPIDoHResolvers), nil
	}
	switch v := val.(type) {
	case string:
		if v == "" || v != strings.TrimSpace(v) {
			return nil, errors.New("test-dns must be a nonempty trimmed string")
		}
		if strings.EqualFold(v, "system") {
			return []string{"system"}, nil
		}
		if strings.EqualFold(v, "auto") {
			return dedupeResolvers(profileDoH, DefaultByeDPIDoHResolvers), nil
		}
		if err := publicListURL(v); err != nil {
			return nil, err
		}
		u, err := url.Parse(v)
		if err != nil {
			return nil, err
		}
		return dedupeResolvers([]string{u.String()}, DefaultByeDPIDoHResolvers), nil
	case []any:
		if len(v) == 0 || len(v) > 16 {
			return nil, errors.New("test-dns list must have between 1 and 16 DoH URLs")
		}
		custom := make([]string, 0, len(v))
		for _, item := range v {
			s := text(item)
			if s == "" || s != strings.TrimSpace(s) {
				return nil, errors.New("test-dns entry must be a nonempty trimmed DoH URL")
			}
			if err := publicListURL(s); err != nil {
				return nil, err
			}
			u, err := url.Parse(s)
			if err != nil {
				return nil, err
			}
			custom = append(custom, u.String())
		}
		return dedupeResolvers(custom, DefaultByeDPIDoHResolvers), nil
	default:
		return nil, errors.New("test-dns must be a string or list of DoH URLs")
	}
}

func publicListURL(value string) error {
	u, err := url.Parse(value)
	if err != nil || u.Scheme != "https" {
		return errors.New("remote list requires public HTTPS")
	}
	if _, err = safeURLs([]any{value}); err != nil {
		return err
	}
	return nil
}
