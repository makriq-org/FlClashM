// Package profilecodec contains pure import/export operations shared by the
// application backend and the engine bridge. It owns no files or runtime state.
package profilecodec

import (
	"bytes"
	"errors"
	"net/netip"
	"slices"
	"strings"

	"go.yaml.in/yaml/v3"
)

type RuleSetInfo struct {
	Behavior string `json:"behavior"`
	Format   string `json:"format"`
}

var (
	errRuleSetEmpty   = errors.New("rule set has no usable entries")
	errRuleSetMixed   = errors.New("rule set mixes domains and IP ranges")
	errRuleSetInvalid = errors.New("rule set is not a readable mrs file")
)
var zstdMagic = []byte{0x28, 0xB5, 0x2F, 0xFD}

func CompileRules(buf []byte, allowEmpty bool) (*RuleSetInfo, []byte, error) {
	if len(buf) > MaxResourceBytes {
		return nil, nil, errResourceLimit
	}
	if bytes.HasPrefix(buf, zstdMagic) {
		behavior, _, err := dumpMrs(buf)
		if err != nil {
			return nil, nil, err
		}
		return ruleSetInfo(formatMrs, behavior), nil, nil
	}
	format, entries := ruleSetEntries(buf)
	if len(entries) == 0 && allowEmpty {
		return ruleSetInfo(format, behaviorClassical), nil, nil
	}
	behavior, keys, err := classifyRuleSet(entries)
	if err != nil {
		return nil, nil, err
	}
	info := ruleSetInfo(format, behavior)
	if behavior == behaviorClassical {
		return info, nil, nil
	}
	mrs, err := encodeMrs(behavior, keys)
	if err != nil {
		return nil, nil, errRuleSetEmpty
	}
	return info, mrs, nil
}

func ruleSetInfo(format ruleFormat, behavior ruleBehavior) *RuleSetInfo {
	formats := map[ruleFormat]string{formatYaml: "yaml", formatText: "text", formatMrs: "mrs"}
	return &RuleSetInfo{Behavior: strings.ToLower(behavior.String()), Format: formats[format]}
}

func ruleSetEntries(buf []byte) (ruleFormat, []string) {
	var schema struct {
		Payload *[]string `yaml:"payload"`
		Rules   *[]string `yaml:"rules"`
	}
	if yaml.Unmarshal(buf, &schema) == nil && (schema.Payload != nil || schema.Rules != nil) {
		var entries []string
		for _, list := range []*[]string{schema.Payload, schema.Rules} {
			if list == nil {
				continue
			}
			for _, entry := range *list {
				if entry = strings.TrimSpace(entry); entry != "" {
					entries = append(entries, entry)
				}
			}
		}
		return formatYaml, entries
	}
	var entries []string
	for _, line := range strings.Split(string(buf), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || line[0] == '#' || strings.HasPrefix(line, "//") {
			continue
		}
		entries = append(entries, line)
	}
	return formatText, entries
}

func classifyRuleSet(entries []string) (ruleBehavior, []string, error) {
	if len(entries) == 0 {
		return behaviorClassical, nil, errRuleSetEmpty
	}
	if slices.ContainsFunc(entries, func(entry string) bool { return strings.Contains(entry, ",") }) {
		behavior, keys := classifyClassical(entries)
		return behavior, keys, nil
	}
	cidrs := make([]string, 0, len(entries))
	for _, entry := range entries {
		if cidr, ok := parseCIDR(entry); ok {
			cidrs = append(cidrs, cidr)
		}
	}
	switch len(cidrs) {
	case 0:
		return behaviorDomain, entries, nil
	case len(entries):
		return behaviorIPCIDR, cidrs, nil
	}
	return behaviorClassical, nil, errRuleSetMixed
}

func classifyClassical(entries []string) (ruleBehavior, []string) {
	domains := make([]string, 0, len(entries))
	cidrs := make([]string, 0, len(entries))
	for _, entry := range entries {
		ruleType, value, ok := strings.Cut(entry, ",")
		if !ok || strings.Contains(value, ",") {
			return behaviorClassical, nil
		}
		value = strings.TrimSpace(value)
		switch strings.ToUpper(strings.TrimSpace(ruleType)) {
		case "DOMAIN":
			if !plainDomain(value) {
				return behaviorClassical, nil
			}
			domains = append(domains, value)
		case "DOMAIN-SUFFIX":
			if !plainDomain(value) {
				return behaviorClassical, nil
			}
			domains = append(domains, "+."+value)
		case "IP-CIDR", "IP-CIDR6":
			if _, err := netip.ParsePrefix(value); err != nil {
				return behaviorClassical, nil
			}
			cidrs = append(cidrs, value)
		default:
			return behaviorClassical, nil
		}
	}
	switch {
	case len(cidrs) == 0:
		return behaviorDomain, domains
	case len(domains) == 0:
		return behaviorIPCIDR, cidrs
	}
	return behaviorClassical, nil
}

// A domain set reads a leading dot, "+" and "*" as wildcards.
func plainDomain(value string) bool {
	return value != "" && value[0] != '.' && !strings.ContainsAny(value, "+*/")
}

func parseCIDR(entry string) (string, bool) {
	if _, err := netip.ParsePrefix(entry); err == nil {
		return entry, true
	}
	if addr, err := netip.ParseAddr(entry); err == nil {
		addr = addr.WithZone("")
		return netip.PrefixFrom(addr, addr.BitLen()).String(), true
	}
	return "", false
}
