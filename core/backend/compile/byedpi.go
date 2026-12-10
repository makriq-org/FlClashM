package compile

import (
	"context"
	"errors"
	"net/url"
	"strings"
)

const ByeDPIFallback = "-n google.com -Qr -f-204 -s1:5+sm -a1 -As -d1 -s3+s -s5+s -q7 -a1 -As -o2 -f-43 -a1 -As -r5 -Mh -s1:5+s -s3:7+sm -a1"

func (e *ExternalCompiler) buildByeDPI(ctx context.Context, raw Object, node *Node) error {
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
		urls, err = safeURLs(raw["test-urls"])
		if err != nil {
			return err
		}
		if len(urls) == 0 {
			return errors.New("test-urls must not be empty")
		}
	} else {
		urls = []string{"https://youtube.com/generate_204"}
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
	resolver := "https://1.1.1.1/dns-query"
	if _, present := raw["test-dns"]; present {
		var err error
		resolver, err = required(raw, "test-dns")
		if err != nil {
			return err
		}
	}
	if strings.EqualFold(resolver, "system") {
		resolver = "system"
	} else if err := publicListURL(resolver); err != nil {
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
			"resolver":          resolver,
			"timeout":           5,
			"requests":          1,
			"concurrency":       4,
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
