package compile

import (
	"embed"
	"net/url"
	"strings"

	"core/backend/netpolicy"
)

//go:embed byebyeedpi-sites/*.sites
var bundledSitePresets embed.FS

var defaultByeDPITestURLs = []any{"builtin:youtube", "builtin:googlevideo"}

// DefaultByeDPIDoHResolvers lists IP-addressed public DoH endpoints used as
// built-in fallbacks during ByeDPI strategy selection without needing a
// bootstrap DNS lookup on the provider's resolver.
var DefaultByeDPIDoHResolvers = []string{
	"https://9.9.9.9/dns-query",
	"https://1.1.1.1/dns-query",
	"https://8.8.8.8/dns-query",
}

var bundledSitePresetNames = map[string]string{
	"youtube":     "byebyeedpi-sites/youtube.sites",
	"googlevideo": "byebyeedpi-sites/googlevideo.sites",
	"discord":     "byebyeedpi-sites/discord.sites",
	"social":      "byebyeedpi-sites/social.sites",
	"telegram":    "byebyeedpi-sites/telegram.sites",
	"cloudflare":  "byebyeedpi-sites/cloudflare.sites",
	"general":     "byebyeedpi-sites/general.sites",
}

func bundledTestPreset(name string) ([]string, bool) {
	path, ok := bundledSitePresetNames[name]
	if !ok {
		return nil, false
	}
	raw, err := bundledSitePresets.ReadFile(path)
	if err != nil {
		return nil, false
	}
	urls := []string{}
	seen := map[string]bool{}
	for _, line := range strings.Split(string(raw), "\n") {
		entry := strings.TrimSpace(line)
		if entry == "" || strings.HasPrefix(entry, "#") {
			continue
		}
		address := entry
		lower := strings.ToLower(address)
		if !strings.HasPrefix(lower, "https://") && !strings.HasPrefix(lower, "http://") {
			address = "https://" + address
		}
		if err := netpolicy.ValidateURL(address); err != nil {
			continue
		}
		u, err := url.Parse(address)
		if err != nil {
			continue
		}
		canonical := u.String()
		if !seen[canonical] {
			seen[canonical] = true
			urls = append(urls, canonical)
		}
	}
	return urls, len(urls) > 0
}

// extractProfileDoH extracts direct, public HTTPS DoH endpoints from a profile
// or user DNS object (nameserver, then fallback), skipping proxy-tagged (#...),
// non-HTTPS, private, or malformed entries.
func extractProfileDoH(dns Object) []string {
	if len(dns) == 0 {
		return nil
	}
	out := []string{}
	seen := map[string]bool{}
	add := func(raw any) {
		switch v := raw.(type) {
		case string:
			addDoHCandidate(v, &out, seen)
		case []any:
			for _, item := range v {
				if s, ok := item.(string); ok {
					addDoHCandidate(s, &out, seen)
				}
			}
		case []string:
			for _, s := range v {
				addDoHCandidate(s, &out, seen)
			}
		}
	}
	add(dns["nameserver"])
	add(dns["fallback"])
	return out
}

func addDoHCandidate(value string, out *[]string, seen map[string]bool) {
	trimmed := strings.TrimSpace(value)
	if trimmed == "" || strings.Contains(trimmed, "#") || strings.ContainsAny(trimmed, " \t\r\n") {
		return
	}
	if !strings.HasPrefix(strings.ToLower(trimmed), "https://") {
		return
	}
	if publicListURL(trimmed) != nil {
		return
	}
	u, err := url.Parse(trimmed)
	if err != nil {
		return
	}
	canonical := u.String()
	if !seen[canonical] {
		seen[canonical] = true
		*out = append(*out, canonical)
	}
}

func dedupeResolvers(groups ...[]string) []string {
	out := []string{}
	seen := map[string]bool{}
	for _, group := range groups {
		for _, value := range group {
			if value == "" || seen[value] {
				continue
			}
			seen[value] = true
			out = append(out, value)
		}
	}
	return out
}
