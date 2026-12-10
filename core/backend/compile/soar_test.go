package compile

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"strconv"
	"strings"
	"testing"
)

var testSoarPubkey = base64.StdEncoding.EncodeToString(make(ed25519.PublicKey, ed25519.PublicKeySize))

func compileSoar(t *testing.T, compiler *ExternalCompiler, node string) (Object, Node, Object, error) {
	t.Helper()
	config := mustProfile(t, "proxies: ["+node+"]")
	if compiler == nil {
		compiler = &ExternalCompiler{}
	}
	nodes, err := compiler.Compile(context.Background(), config, defaults())
	if err != nil {
		return nil, Node{}, nil, err
	}
	if len(nodes) != 1 {
		t.Fatal("missing soar node")
	}
	raw := nodes[0].Files["built-in-proxies/soar/"+nodes[0].ID+"/config.template.json"]
	if raw == "" {
		t.Fatal("missing soar config.template.json")
	}
	native := Object{}
	if err := json.Unmarshal([]byte(raw), &native); err != nil {
		t.Fatal(err)
	}
	proxy := object(list(config["proxies"])[0])
	return native, nodes[0], proxy, nil
}

func TestSoarDefaults(t *testing.T) {
	native, node, proxy, err := compileSoar(t, nil, `{name: Soar, type: soar, zone: T.Example.COM., pubkey: '`+testSoarPubkey+`'}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["zone"] != "t.example.com" || native["pubkey"] != testSoarPubkey || native["tcp"] != "auto" {
		t.Fatalf("unexpected defaults: %v", native)
	}
	if native["discover"] != false {
		t.Fatalf("small default resolver list must not enable discovery: %v", native)
	}
	resolvers := list(native["resolvers"])
	if len(resolvers) != 1 || text(resolvers[0]) != soarSystemDNS {
		t.Fatalf("unexpected default resolvers: %v", native["resolvers"])
	}
	if len(list(native["candidates"])) != 0 {
		t.Fatalf("unexpected candidates: %v", native["candidates"])
	}
	socks := object(native["socks"])
	if socks["listen"] != "127.0.0.1:"+strconv.Itoa(node.Port) || text(socks["username"]) == "" || text(socks["password"]) == "" {
		t.Fatalf("unexpected socks config: %v", socks)
	}
	if node.Port < 36800 || node.Port >= 36800+256 || node.UDP || node.AlwaysOn {
		t.Fatalf("unexpected node plan: %+v", node)
	}
	if node.Metadata["depends-on-system-dns"] != "true" {
		t.Fatalf("expected depends-on-system-dns=true, got %+v", node.Metadata)
	}
	if node.Metadata["soar-discover"] != "false" {
		t.Fatalf("expected soar-discover=false, got %+v", node.Metadata)
	}
	if proxy["type"] != "socks5" || proxy["udp"] != false || proxy["port"] != node.Port {
		t.Fatalf("unexpected rewritten proxy: %v", proxy)
	}
}

func TestSoarExplicitSmallResolversSkipDiscovery(t *testing.T) {
	native, node, _, err := compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', tcp: only, always-on: true, resolvers: ['1.1.1.1', '8.8.8.8:5353', '[2001:4860::1]:5353']}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["tcp"] != "only" || native["discover"] != false || !node.AlwaysOn {
		t.Fatalf("unexpected config: %v, node=%+v", native, node)
	}
	if node.Metadata["depends-on-system-dns"] != "false" {
		t.Fatalf("explicit resolvers must not depend on system dns: %+v", node.Metadata)
	}
	resolvers := list(native["resolvers"])
	if len(resolvers) != 3 || text(resolvers[0]) != "1.1.1.1:53" || text(resolvers[1]) != "8.8.8.8:5353" || text(resolvers[2]) != "[2001:4860::1]:5353" {
		t.Fatalf("unexpected resolvers: %v", resolvers)
	}
}

func TestSoarBuiltinAndMultipleResolverLists(t *testing.T) {
	native, node, _, err := compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: ['system', '1.1.1.1:5353', 'builtin:ru', 'builtin:global', 'builtin:cn', 'builtin:ir']}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["discover"] != true {
		t.Fatalf("builtin lists must enable discovery: %v", native)
	}
	if node.Metadata["depends-on-system-dns"] != "true" || node.Metadata["soar-discover"] != "true" {
		t.Fatalf("expected depends-on-system-dns=true and soar-discover=true, got %+v", node.Metadata)
	}
	direct := list(native["resolvers"])
	if len(direct) != 2 || text(direct[0]) != soarSystemDNS || text(direct[1]) != "1.1.1.1:5353" {
		t.Fatalf("direct resolvers must keep system + explicit literals: %v", direct)
	}
	candidates := make([]string, 0, len(list(native["candidates"])))
	for _, item := range list(native["candidates"]) {
		candidates = append(candidates, text(item))
	}
	// Duplicate IP 1.1.1.1 from builtin:global must be deduplicated keeping explicit 1.1.1.1:5353.
	if contains(candidates, "1.1.1.1:53") {
		t.Fatalf("duplicate IP 1.1.1.1 leaked into candidates")
	}
	// Expanded builtin:ru entries must appear before global/cn/ir.
	for _, expected := range []string{"77.88.8.8:53", "62.76.76.62:53", "195.208.4.1:53", "188.93.16.19:53", "193.58.251.251:53", "83.220.169.155:53"} {
		if !contains(candidates, expected) {
			t.Fatalf("missing expanded RU resolver %s in candidates", expected)
		}
	}
	if len(candidates) < 250 {
		t.Fatalf("expected combined builtin lists (ru+global+cn+ir) to yield >250 candidates, got %d", len(candidates))
	}
}

func TestSoarLargeResolverPoolsAutoEnableDiscovery(t *testing.T) {
	// 1. CIDR > 16 hosts automatically triggers discovery.
	native, _, _, err := compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: ['198.51.100.0/26']}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["discover"] != true {
		t.Fatalf("CIDR > 16 hosts must enable discovery")
	}
	if len(list(native["resolvers"])) != 0 || len(list(native["candidates"])) != 62 {
		t.Fatalf("expected 0 direct and 62 CIDR candidates, got direct=%d candidates=%d", len(list(native["resolvers"])), len(list(native["candidates"])))
	}

	// 2. More than 16 explicit IPs keep first 16 direct and spill the rest to candidates.
	ips := make([]string, 20)
	for i := range ips {
		ips[i] = fmt.Sprintf("'198.51.100.%d'", i+1)
	}
	native, _, _, err = compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: [`+strings.Join(ips, ", ")+`]}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["discover"] != true {
		t.Fatalf(">16 explicit resolvers must enable discovery")
	}
	if len(list(native["resolvers"])) != 16 || len(list(native["candidates"])) != 4 {
		t.Fatalf("expected 16 direct and 4 overflow candidates, got direct=%d candidates=%d", len(list(native["resolvers"])), len(list(native["candidates"])))
	}

	// 3. Remote HTTPS resolver list works for Soar via ExternalCompiler.Lists.
	bodyLines := make([]string, 25)
	for i := range bodyLines {
		bodyLines[i] = fmt.Sprintf("203.0.113.%d", i+1)
	}
	compiler := &ExternalCompiler{
		Lists: resolvedLists{listKey("soar", "https://example.com/soar.txt"): strings.Join(bodyLines, "\n")},
	}
	native, _, _, err = compileSoar(t, compiler, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: ['https://example.com/soar.txt']}`)
	if err != nil {
		t.Fatal(err)
	}
	if native["discover"] != true || len(list(native["candidates"])) != 25 {
		t.Fatalf("remote list should populate 25 discovery candidates: discover=%v candidates=%d", native["discover"], len(list(native["candidates"])))
	}
}

func TestStormDNSBuiltinResolverLists(t *testing.T) {
	config := mustProfile(t, "proxies: [{name: Storm, type: stormdns, domains: [example.com], encryption: chacha20, encryption-key: secret, resolvers: ['system', '77.88.8.8:5353', 'builtin:ru', 'builtin:global']}]\n")
	nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
	if err != nil {
		t.Fatal(err)
	}
	body := nodes[0].Files["built-in-proxies/stormdns/"+nodes[0].ID+"/client_resolvers.template"]
	lines := strings.Split(strings.TrimSpace(body), "\n")
	if len(lines) < 25 {
		t.Fatalf("expected expanded builtin:ru + builtin:global in stormdns template, got %d lines", len(lines))
	}
	if lines[0] != stormSystemDNS || lines[1] != "77.88.8.8:5353" {
		t.Fatalf("unexpected header lines: %v", lines[:2])
	}
	// Duplicate IP 77.88.8.8 from builtin:ru must not overwrite explicit port 5353.
	if contains(lines, "77.88.8.8") {
		t.Fatalf("duplicate IP 77.88.8.8 leaked into stormdns resolvers")
	}
	for _, expected := range []string{"77.88.8.1", "62.76.76.62", "195.208.4.1", "188.93.16.19", "193.58.251.251", "1.1.1.1", "8.8.8.8"} {
		if !contains(lines, expected) {
			t.Fatalf("missing resolver %s in stormdns builtin expansion", expected)
		}
	}
}

func TestSoarValidation(t *testing.T) {
	shortKey := base64.StdEncoding.EncodeToString([]byte("short"))
	longZone := strings.Repeat("a", 40) + ".example.com"
	cases := map[string]string{
		"missing zone":          `{name: S, type: soar, pubkey: '` + testSoarPubkey + `'}`,
		"bad zone":              `{name: S, type: soar, zone: 'bad zone!', pubkey: '` + testSoarPubkey + `'}`,
		"oversized zone":        `{name: S, type: soar, zone: '` + longZone + `', pubkey: '` + testSoarPubkey + `'}`,
		"missing pubkey":        `{name: S, type: soar, zone: t.example.com}`,
		"invalid base64 pubkey": `{name: S, type: soar, zone: t.example.com, pubkey: 'not-base64!!!'}`,
		"wrong length pubkey":   `{name: S, type: soar, zone: t.example.com, pubkey: '` + shortKey + `'}`,
		"untrimmed pubkey":      `{name: S, type: soar, zone: t.example.com, pubkey: ' ` + testSoarPubkey + ` '}`,
		"bad tcp mode":          `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', tcp: quic}`,
		"empty resolvers":       `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', resolvers: []}`,
		"unknown builtin":       `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', resolvers: ['builtin:mars']}`,
		"unknown builtin storm": `{name: S, type: stormdns, domains: [example.com], encryption: chacha20, encryption-key: k, resolvers: ['builtin:mars']}`,
		"forbidden udp":         `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', udp: true}`,
		"forbidden discover":    `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', discover: true}`,
		"forbidden country":     `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', discover-country: ru}`,
		"forbidden listen":      `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', listen: '127.0.0.1:7000'}`,
		"forbidden forward":     `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', forward: 'example.com:443'}`,
		"forbidden socks":       `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', socks: {listen: '127.0.0.1:1080'}}`,
		"forbidden config":      `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', config: '/tmp/a.json'}`,
		"forbidden cache-path":  `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', cache-path: '/tmp/c.json'}`,
		"oversized cidr":        `{name: S, type: soar, zone: t.example.com, pubkey: '` + testSoarPubkey + `', resolvers: ['10.0.0.0/8']}`,
	}
	for name, spec := range cases {
		t.Run(name, func(t *testing.T) {
			config := mustProfile(t, "proxies: ["+spec+"]")
			if _, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults()); err == nil {
				t.Fatalf("expected validation error for %s", name)
			}
		})
	}
}

func TestSoarSystemSourceOrderPreserved(t *testing.T) {
	// Direct mode: explicit before system keeps its position.
	native, _, _, err := compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: ['1.1.1.1:5353', 'system', '8.8.8.8']}`)
	if err != nil {
		t.Fatal(err)
	}
	direct := list(native["resolvers"])
	if len(direct) != 3 || text(direct[0]) != "1.1.1.1:5353" || text(direct[1]) != soarSystemDNS || text(direct[2]) != "8.8.8.8:53" {
		t.Fatalf("system marker lost source position in direct mode: %v", direct)
	}

	// Discovery mode: system still stays in direct at its source position and never enters candidates.
	native, _, _, err = compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: ['1.1.1.1:5353', 'system', 'builtin:ru']}`)
	if err != nil {
		t.Fatal(err)
	}
	direct = list(native["resolvers"])
	if len(direct) != 2 || text(direct[0]) != "1.1.1.1:5353" || text(direct[1]) != soarSystemDNS {
		t.Fatalf("system marker lost source position in discovery mode: %v", direct)
	}
	for _, cand := range list(native["candidates"]) {
		if text(cand) == soarSystemDNS {
			t.Fatal("system marker leaked into discovery candidates")
		}
	}
}

func TestResolverExpansionBoundedBudget(t *testing.T) {
	// 256 repeated /16 prefixes plus system must stay within maxResolverHosts - 16 without OOM.
	entries := make([]string, 0, 260)
	entries = append(entries, "'system'")
	for range 256 {
		entries = append(entries, "'198.18.0.0/16'")
	}
	entries = append(entries, "'198.19.0.0/16'")
	native, _, _, err := compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: [`+strings.Join(entries, ", ")+`]}`)
	if err != nil {
		t.Fatal(err)
	}
	if got := len(list(native["candidates"])); got != maxResolverHosts-16 {
		t.Fatalf("expected %d bounded candidates with system reserve, got %d", maxResolverHosts-16, got)
	}

	// Invalid trailing entry after budget exhaustion must still fail validation.
	entries = append(entries, "'not-a-resolver'")
	if _, _, _, err := compileSoar(t, nil, `{name: Soar, type: soar, zone: t.example.com, pubkey: '`+testSoarPubkey+`', resolvers: [`+strings.Join(entries, ", ")+`]}`); err == nil {
		t.Fatal("expected invalid entry after budget exhaustion to fail validation")
	}
}

func TestExternalNodeReservesExternalControllerPort(t *testing.T) {
	compiler := &ExternalCompiler{}
	baseConfig := func() Object {
		return Object{
			"proxies": []any{
				Object{
					"name":   "Soar",
					"type":   "soar",
					"zone":   "t.example.com",
					"pubkey": testSoarPubkey,
				},
			},
		}
	}

	nodes, err := compiler.Compile(context.Background(), baseConfig(), Object{"external-controller": ""})
	if err != nil {
		t.Fatal(err)
	}
	defaultPort := nodes[0].Port

	// Active external-controller on the node's preferred port must be avoided.
	patch := Object{"external-controller": fmt.Sprintf("127.0.0.1:%d", defaultPort)}
	nodes, err = compiler.Compile(context.Background(), baseConfig(), patch)
	if err != nil {
		t.Fatal(err)
	}
	if nodes[0].Port == defaultPort {
		t.Fatalf("node collided with active external-controller port %d", defaultPort)
	}

	// Disabled external-controller in patch overrides config and keeps the default port.
	cfgWithDisabled := baseConfig()
	cfgWithDisabled["external-controller"] = fmt.Sprintf("127.0.0.1:%d", defaultPort)
	nodes, err = compiler.Compile(context.Background(), cfgWithDisabled, Object{"external-controller": ""})
	if err != nil {
		t.Fatal(err)
	}
	if nodes[0].Port != defaultPort {
		t.Fatalf("disabled external-controller changed node port: got %d want %d", nodes[0].Port, defaultPort)
	}
}
