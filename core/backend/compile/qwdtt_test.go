package compile

import (
	"context"
	"encoding/json"
	"strconv"
	"testing"
)

func compileQwdtt(t *testing.T, node string) (Object, Node, error) {
	t.Helper()
	config := mustProfile(t, "proxies: ["+node+"]")
	nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults(), "https://example.com/check")
	if err != nil {
		return nil, Node{}, err
	}
	if len(nodes) != 1 {
		t.Fatal("missing qwdtt node")
	}
	raw := nodes[0].Files["built-in-proxies/qwdtt/"+nodes[0].ID+"/config.json"]
	native := Object{}
	if raw == "" {
		t.Fatal("missing qwdtt config.json")
	}
	if err := json.Unmarshal([]byte(raw), &native); err != nil {
		t.Fatal(err)
	}
	return native, nodes[0], nil
}

func TestQwdttDefaults(t *testing.T) {
	native, node, err := compileQwdtt(t, `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, activation: always}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["tunnel"] != "wireguard" || native["obfs"] != "audio" || native["turn-transport"] != "udp" {
		t.Fatalf("defaults: %v", native)
	}
	if native["workers"] != float64(9) || native["udp"] != true || native["dns-server"] != "system" {
		t.Fatalf("defaults: %v", native)
	}
	if native["go-dns"] != "operator" {
		t.Fatalf("default bootstrap resolver: %v", native["go-dns"])
	}
	// qWDTT сам создаёт звонок через VK Teams: ссылки на звонки не нужны.
	if native["vk-auth"] != "teams" {
		t.Fatalf("VK auth mode: %v", native["vk-auth"])
	}
	if _, ok := native["vk-hashes"]; ok {
		t.Fatalf("call links must not be compiled: %v", native)
	}
	if _, ok := native["vk-anon-path"]; ok {
		t.Fatalf("anonymous VK path must not be compiled: %v", native)
	}
	socks := object(native["socks"])
	if socks["listen"] != "127.0.0.1:"+strconv.Itoa(node.Port) || socks["auth"] != true || socks["udp-token"] != true {
		t.Fatalf("socks: %v", socks)
	}
	if node.Metadata["depends-on-system-dns"] != "true" || node.UDP != true || node.Activation == nil {
		t.Fatalf("node metadata: %+v", node)
	}
}

func TestQwdttExplicitFields(t *testing.T) {
	native, node, err := compileQwdtt(t, `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, tunnel: wireguard-direct, workers: 27, obfs: video, udp: false, turn-transport: tcp, turn-servers: ['192.0.2.10', '192.0.2.20:443', '[2001:db8::1]', '[2001:db8::2]:443'], turn-port: 3478, dns-server: '1.1.1.1:5353', activation: always}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["tunnel"] != "wireguard-direct" || native["workers"] != float64(27) || native["obfs"] != "video" || native["turn-transport"] != "tcp" {
		t.Fatalf("native: %v", native)
	}
	if native["turn-port"] != float64(3478) {
		t.Fatalf("native: %v", native)
	}
	// dns-server задаёт резолвер самого qWDTT, а DNS туннеля всегда серверный.
	if native["go-dns"] != "custom:1.1.1.1:5353" || native["dns-server"] != "system" {
		t.Fatalf("dns: %v / %v", native["go-dns"], native["dns-server"])
	}
	if node.Metadata["depends-on-system-dns"] != "" {
		t.Fatalf("explicit resolver must not depend on the physical DNS: %+v", node.Metadata)
	}
	if native["udp"] != false {
		t.Fatalf("udp must be disabled: %v", native)
	}
	if object(native["socks"])["udp-token"] != false {
		t.Fatal("udp token must be disabled together with UDP")
	}
	servers := list(native["turn-servers"])
	if len(servers) != 4 || text(servers[1]) != "192.0.2.20:443" || text(servers[2]) != "[2001:db8::1]" {
		t.Fatalf("turn-servers: %v", native["turn-servers"])
	}
}

func TestQwdttUnifiedObfs(t *testing.T) {
	native, _, err := compileQwdtt(t, `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, workers: 54, obfs: unified, activation: always}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["obfs"] != "unified" || native["workers"] != float64(54) {
		t.Fatalf("native: %v", native)
	}
}

func TestQwdttValidation(t *testing.T) {
	cases := map[string]string{
		"workers not a multiple of nine": `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, workers: 28, activation: always}`,
		"workers below one call":         `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, workers: 8, activation: always}`,
		"workers zero":                   `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, workers: 0, activation: always}`,
		"workers above six calls":        `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, workers: 63, activation: always}`,
		"call links are gone":            `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, vk-hashes: [h1], activation: always}`,
		"bad tunnel":                     `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, tunnel: udp, activation: always}`,
		"bad obfs":                       `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, obfs: text, activation: always}`,
		"bad turn transport":             `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, turn-transport: quic, activation: always}`,
		"bad turn port":                  `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, turn-port: 0, activation: always}`,
		"bad turn server":                `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, turn-servers: ['host:0'], activation: always}`,
		"semicolon turn server":          `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, turn-servers: ['192.0.2.10;192.0.2.20'], activation: always}`,
		"semicolon server":               `{name: Qw, type: qwdtt, server: 'vpn.example.com;evil', port: 56003, password: secret, activation: always}`,
		"bad dns":                        `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, dns-server: dns.example.com, activation: always}`,
		"hostname dns":                   `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, dns-server: 'dns.example.com:53', activation: always}`,
		"system port":                    `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, dns-server: 'system:53', activation: always}`,
		"pipe password":                  `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: 'abc|def', activation: always}`,
		"space password":                 `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: ' abc ', activation: always}`,
		"empty password":                 `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: '', activation: always}`,
		"owned listener":                 `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, socks: '127.0.0.1:1', activation: always}`,
		"owned bootstrap dns":            `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, go-dns: yandex, activation: always}`,
		"owned teams cache":              `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, teams-cache: '/tmp/t.json', activation: always}`,
		"unknown field":                  `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, fld: 1, activation: always}`,
	}
	for name, source := range cases {
		t.Run(name, func(t *testing.T) {
			if _, _, err := compileQwdtt(t, source); err == nil {
				t.Fatal("invalid node accepted")
			}
		})
	}
}

func TestQwdttCaseInsensitiveSystemDNSAndSelectGroups(t *testing.T) {
	config := mustProfile(t, `
proxies:
  - {name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, dns-server: SYSTEM, turn-servers: ['2001:db8::1']}
proxy-groups:
  - {name: Main, type: select, proxies: [Qw, DIRECT]}
  - {name: Auto, type: fallback, url: 'https://example.com/check', proxies: [DIRECT, Qw]}
`)
	nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults(), "https://example.com/check")
	if err != nil {
		t.Fatal(err)
	}
	if len(nodes) != 1 {
		t.Fatalf("expected 1 node, got %d", len(nodes))
	}
	native := Object{}
	if err := json.Unmarshal([]byte(nodes[0].Files["built-in-proxies/qwdtt/"+nodes[0].ID+"/config.json"]), &native); err != nil {
		t.Fatal(err)
	}
	if native["go-dns"] != "operator" || nodes[0].Metadata["depends-on-system-dns"] != "true" {
		t.Fatalf("case-insensitive SYSTEM dns failed: %v %+v", native["go-dns"], nodes[0].Metadata)
	}
	servers := list(native["turn-servers"])
	if len(servers) != 1 || text(servers[0]) != "[2001:db8::1]" {
		t.Fatalf("bare IPv6 turn-server not bracketed: %v", servers)
	}
	selectors, _ := nodes[0].Activation["selector-groups"].([]string)
	defaultsList, _ := nodes[0].Activation["default-selected-groups"].([]string)
	resetsList, _ := nodes[0].Activation["reset-selected-groups"].([]string)
	if len(selectors) != 1 || selectors[0] != "Main" {
		t.Fatalf("selector-groups=%v", nodes[0].Activation["selector-groups"])
	}
	if len(defaultsList) != 1 || defaultsList[0] != "Main" {
		t.Fatalf("default-selected-groups=%v", nodes[0].Activation["default-selected-groups"])
	}
	if len(resetsList) != 1 || resetsList[0] != "Main" {
		t.Fatalf("reset-selected-groups=%v", nodes[0].Activation["reset-selected-groups"])
	}
}

func TestSelectGroupDefaultsRespectDefaultSelectedFiltersAndSort(t *testing.T) {
	// default-selected: DIRECT не должен будить Qw при старте, но сброс
	// ForceSet("") вернёт первый элемент Qw (reset-selected-groups).
	// include-all-proxies с filter: '^S$' исключает Qw; без фильтра mihomo
	// сортирует имена (A-Other < Z-Qw).
	config := mustProfile(t, `
proxies:
  - {name: Z-Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret}
  - {name: A-Other, type: direct}
  - {name: S, type: direct}
proxy-groups:
  - {name: WithDefault, type: select, proxies: [Z-Qw, DIRECT], default-selected: DIRECT}
  - {name: Filtered, type: select, include-all-proxies: true, filter: '^S$'}
  - {name: Sorted, type: select, include-all-proxies: true}
  - {name: Excluded, type: select, proxies: [Z-Qw, DIRECT], exclude-filter: '^Z-Qw$'}
`)
	nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults(), "https://example.com/check")
	if err != nil {
		t.Fatal(err)
	}
	if len(nodes) != 1 {
		t.Fatalf("expected 1 node, got %d", len(nodes))
	}
	selectors, _ := nodes[0].Activation["selector-groups"].([]string)
	defaultsList, _ := nodes[0].Activation["default-selected-groups"].([]string)
	resetsList, _ := nodes[0].Activation["reset-selected-groups"].([]string)
	if len(defaultsList) != 0 {
		t.Fatalf("Z-Qw must not be default-selected in any group, got %v", defaultsList)
	}
	if len(resetsList) != 1 || resetsList[0] != "WithDefault" {
		t.Fatalf("expected only WithDefault in reset-selected-groups, got %v", resetsList)
	}
	if len(selectors) != 2 || selectors[0] != "WithDefault" || selectors[1] != "Sorted" {
		t.Fatalf("expected [WithDefault Sorted] in selector-groups, got %v", selectors)
	}
}

func TestSelectGroupEmptyFallbackIncludesNode(t *testing.T) {
	config := mustProfile(t, `
proxies:
  - {name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret}
proxy-groups:
  - {name: Reserve, type: fallback, proxies: [DIRECT, Qw]}
  - {name: Main, type: select, proxies: [DIRECT], exclude-type: direct, empty-fallback: Qw}
  - {name: NonEmpty, type: select, proxies: [DIRECT], empty-fallback: Qw}
`)
	nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults(), "https://example.com/check")
	if err != nil {
		t.Fatal(err)
	}
	if len(nodes) != 1 {
		t.Fatalf("expected 1 node, got %d", len(nodes))
	}
	selectors, _ := nodes[0].Activation["selector-groups"].([]string)
	defaultsList, _ := nodes[0].Activation["default-selected-groups"].([]string)
	resetsList, _ := nodes[0].Activation["reset-selected-groups"].([]string)
	if len(selectors) != 1 || selectors[0] != "Main" {
		t.Fatalf("selector-groups=%v", selectors)
	}
	if len(defaultsList) != 1 || defaultsList[0] != "Main" {
		t.Fatalf("default-selected-groups=%v", defaultsList)
	}
	if len(resetsList) != 1 || resetsList[0] != "Main" {
		t.Fatalf("reset-selected-groups=%v", resetsList)
	}
}
