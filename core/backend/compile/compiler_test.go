package compile

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"reflect"
	"strings"
	"testing"
	"time"

	"core/backend"
)

func mustProfile(t *testing.T, source string) Object {
	t.Helper()
	value, err := ParseProfile(source)
	if err != nil {
		t.Fatal(err)
	}
	return value
}
func TestYAMLCompatibility(t *testing.T) {
	value := mustProfile(t, `a: &a {port: 80, keep: true}
b: &b {port: 81}
proxies:
 - <<: [*a, *b]
   port: 82
   name: "yes"
   10: ten
`)
	node := object(list(value["proxies"])[0])
	if node["port"] != int64(82) || node["keep"] != true || node["name"] != "yes" || node["10"] != "ten" {
		t.Fatalf("merge and scalar semantics: %#v", node)
	}
	if got := mustProfile(t, "a: &a {p: 1}\nb: &b {p: 2}\nnode: {<<: [*a, *b]}\n"); object(got["node"])["p"] != int64(2) {
		t.Fatalf("legacy last merge wins: %#v", got)
	}
	for _, source := range []string{"a: 1\na: 2", "a: &a [*a]", "[a,b]", "a: b\n---\nc: d"} {
		if _, err := ParseProfile(source); err == nil {
			t.Errorf("accepted malformed profile %q", source)
		}
	}
}
func prepared(t *testing.T, c Compiler, request Input) Prepared {
	t.Helper()
	raw, err := json.Marshal(request)
	if err != nil {
		t.Fatal(err)
	}
	plan, err := c.Compile(context.Background(), backend.Input(raw), 7)
	if err != nil {
		t.Fatal(err)
	}
	if plan.Generation() != 7 {
		t.Fatal("lost generation")
	}
	var p Prepared
	if err = json.Unmarshal(plan.Payload(), &p); err != nil {
		t.Fatal(err)
	}
	return p
}

func TestExplicitEmptyTestURLRetainsEmptySetting(t *testing.T) {
	c := Compiler{Nodes: &ExternalCompiler{}, Validate: func(context.Context, Object) error { return nil }}
	request := Input{Version: 1, Profile: &RawProfile{ID: "manual", Text: "proxies: [{name: Bye, type: byedpi, strategy: '--disorder 1'}]"}, Settings: Object{"appSetting": Object{"testUrl": ""}}}
	result := prepared(t, c, request)
	if result.TestURL != "" || len(result.Nodes) != 1 {
		t.Fatalf("explicit empty URL changed setting: %#v", result)
	}
	delete(object(request.Settings["appSetting"]), "testUrl")
	result = prepared(t, c, request)
	if result.TestURL != "https://www.gstatic.com/generate_204" {
		t.Fatal("missing setting did not retain default testUrl")
	}
}
func TestProfileSettingsSecurityAndOverrides(t *testing.T) {
	c := Compiler{Capabilities: Capabilities{Platform: "android", HomeDir: "/home/test", ProfilesDir: "/home/test/profiles"}, Validate: func(ctx context.Context, value Object) error { return ctx.Err() }}
	request := Input{Version: 1, Profile: &RawProfile{ID: "profile-1", Text: `mixed-port: 9091
ipv6: false
find-process-mode: invalid
log-level: warning
tun: {enable: false, stack: system}
dns: {enable: false}
secret: '  token  '
external-ui: /private/path
proxy-groups: [{name: Auto, description: Description, type: url-test, lazy: false}]
proxy-providers: {one: {type: http, url: 'https://example.com/p.yaml', path: /unsafe}}
rules: [MATCH,DIRECT]
`, Metadata: Object{"providerHeaders": Object{"flclashm-androidsecure": "true"}, "selectedMap": Object{"Auto": "DIRECT"}}}, Settings: Object{"patchClashConfig": Object{"find-process-mode": "strict", "tun": Object{"enable": false}}, "vpnProps": Object{"accessControl": Object{"enable": true, "mode": "acceptSelected", "acceptList": []any{"com.makriq.flclash", "com.example.app"}}}}}
	result := prepared(t, c, request)
	if result.Config["mixed-port"] != float64(0) || result.Config["ipv6"] != false || result.Config["find-process-mode"] != "strict" || result.Config["secret"] != "token" {
		t.Fatalf("security and provider hints: %#v", result.Config)
	}
	tun := object(result.Config["tun"])
	if tun["enable"] != false || tun["stack"] != "system" {
		t.Fatalf("Tun enable changed by provider: %#v", tun)
	}
	if result.Config["external-ui"] != "/home/test/zashboard" || len(result.Diagnostics) != 1 {
		t.Fatal("local Android path policy")
	}
	path := object(object(result.Config["proxy-providers"])["one"])["path"]
	if path != "/home/test/profiles/providers/profile-1/proxies/"+md5Text("https://example.com/p.yaml") {
		t.Fatalf("provider path %v", path)
	}
	access := object(object(result.CoreState["vpn-props"])["accessControl"])
	if !reflect.DeepEqual(access["acceptList"], []any{"com.example.app"}) {
		t.Fatalf("self bypass: %#v", access)
	}
	if object(list(result.Config["proxy-groups"])[0])["lazy"] != false {
		t.Fatal("profile health check policy changed")
	}
	if !containsAny(list(object(result.Config["dns"])["nameserver"]), "system://") {
		t.Fatal("disabled profile DNS needs system fallback")
	}
	// UI override ignores advisory hints; security still applies to the result.
	request.Settings["appSetting"] = Object{"overrideNetworkSettings": true}
	result = prepared(t, c, request)
	if object(result.Config["tun"])["stack"] != "mixed" || result.Config["ipv6"] != true || result.Config["mixed-port"] != float64(0) {
		t.Fatal("override/security ordering")
	}
}
func containsAny(values []any, target any) bool {
	for _, v := range values {
		if reflect.DeepEqual(v, target) {
			return true
		}
	}
	return false
}
func TestScriptPreparationAndRuleOverride(t *testing.T) {
	c := Compiler{Scripts: JavaScript{}, Validate: func(context.Context, Object) error { return nil }}
	request := Input{Version: 1, Profile: &RawProfile{ID: "p", Text: "rules: [old]\n", Metadata: Object{"overrideData": Object{"enable": true, "rule": Object{"type": "added", "addedRules": []any{Object{"value": "new"}}}}}}, Settings: Object{}}
	result := prepared(t, c, request)
	if !reflect.DeepEqual(result.Config["rules"], []any{"new", "old"}) {
		t.Fatalf("rules %#v", result.Config["rules"])
	}
	request.Settings["scriptProps"] = Object{"currentId": "js", "scripts": []any{Object{"id": "js", "content": `async function main(config) { config.rules=['script']; delete config['proxy-providers']; return config; }`}}}
	result = prepared(t, c, request)
	if !reflect.DeepEqual(result.Config["rules"], []any{"script"}) {
		t.Fatalf("script not authoritative %#v", result.Config["rules"])
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := c.Scripts.Evaluate(ctx, `function main(c){while(true){}}`, Object{}); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancel: %v", err)
	}
	_, err := JavaScript{Timeout: 20 * time.Millisecond}.Evaluate(context.Background(), `function main(c){while(true){}}`, Object{})
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("unbounded script: %v", err)
	}
	if _, err = (JavaScript{}).Evaluate(context.Background(), `function main(c){return require('fs')}`, Object{}); err == nil {
		t.Fatal("host binding exposed")
	}
}
func TestPreparationDoesNotMutateInputsAndRequiresValidation(t *testing.T) {
	request := Input{Version: 1, Profile: &RawProfile{ID: "p", Text: "proxies: []\n"}, Settings: Object{"patchClashConfig": Object{"dns": Object{"enable": true}}}}
	before, _ := json.Marshal(request)
	c := Compiler{Validate: func(context.Context, Object) error { return errors.New("engine rejected plan") }}
	raw, _ := json.Marshal(request)
	if _, err := c.Compile(context.Background(), raw, 1); err == nil {
		t.Fatal("validator failure ignored")
	}
	c.Validate = func(context.Context, Object) error { return nil }
	prepared(t, c, request)
	after, _ := json.Marshal(request)
	if string(before) != string(after) {
		t.Fatal("input mutated")
	}
}
func TestExternalTransportCompilation(t *testing.T) {
	cases := []struct{ kind, source, file, expected string }{
		{"naiveproxy", `{name: Naive, type: naiveproxy, server: '[2001:4860:4860::8888]', port: 443, username: 'u@x', password: 'p:y', transport: https}`, "config.json", `https://u%40x:p%3Ay@[2001:4860:4860::8888]:443`},
		{"byedpi", `{name: Bye, type: byedpi, strategy: '-d1 -s2'}`, "config.json", `-d1 -s2`},
		{"olcrtc", `{name: Olc, type: olcrtc, provider: jitsi, room: room, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'}`, "config.yaml", `@flclashm-system-dns@`},
		{"stormdns", `{name: Storm, type: stormdns, domains: ['V.EXAMPLE.COM.', 'example.com'], encryption: chacha20, encryption-key: key, preset: bulk, startup-mode: verified}`, "client_config.toml", `LOG_BASED_MTU_VERIFY = true`},
		{"qwdtt", `{name: Qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, tunnel: raw-ip, workers: 18, obfs: video, udp: true, turn-transport: tcp, turn-servers: ['192.0.2.10', '192.0.2.20:443'], turn-port: 3478, dns-server: system}`, "config.json", `"captcha-mode":"native"`},
	}
	for _, tt := range cases {
		t.Run(tt.kind, func(t *testing.T) {
			config := mustProfile(t, "proxies: ["+tt.source+"]")
			nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
			if err != nil {
				t.Fatal(err)
			}
			if len(nodes) != 1 {
				t.Fatal("missing node")
			}
			node := nodes[0]
			proxy := object(list(config["proxies"])[0])
			user, password := text(proxy["username"]), text(proxy["password"])
			if proxy["type"] != "socks5" || proxy["server"] != "127.0.0.1" ||
				user == "" || password == "" || user != node.Metadata["service-auth-user"] || password != node.Metadata["service-auth-password"] {
				t.Fatal("engine proxy does not match the authenticated loopback node")
			}
			if want := tt.kind == "byedpi" || tt.kind == "qwdtt"; node.UDP != want || proxy["udp"] != want || (proxy["flclashm-udp-token"] == true) != want {
				t.Fatal("built-in proxy compiled with the wrong UDP settings")
			}
			key := "built-in-proxies/" + tt.kind + "/" + node.ID + "/" + tt.file
			artifact := node.Files[key]
			if !strings.Contains(artifact, tt.expected) {
				t.Fatalf("native configuration %s: %s", key, artifact)
			}
			if tt.kind == "stormdns" && !strings.Contains(artifact, "UPLOAD_COMPRESSION_TYPE = 1") {
				t.Fatal("preset not rendered")
			}
			nextConfig := mustProfile(t, "proxies: ["+tt.source+"]")
			again, err := (&ExternalCompiler{}).Compile(context.Background(), nextConfig, defaults())
			if err != nil || len(again) != 1 || !reflect.DeepEqual(again[0], node) || !reflect.DeepEqual(nextConfig, config) {
				t.Fatal("unchanged listener configuration did not recompile identically")
			}
		})
	}
}

func TestByeDPIExplicitUDPSettings(t *testing.T) {
	for _, tc := range []struct {
		field string
		udp   bool
	}{{"true", true}, {"false", false}} {
		config := mustProfile(t, "proxies: [{name: Bye, type: byedpi, strategy: '-d1', udp: "+tc.field+"}]")
		nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
		if err != nil {
			t.Fatal(err)
		}
		proxy := object(list(config["proxies"])[0])
		if len(nodes) != 1 || nodes[0].UDP != tc.udp || proxy["udp"] != tc.udp || (proxy["flclashm-udp-token"] == true) != tc.udp {
			t.Fatal("ByeDPI did not honor the configured UDP setting")
		}
	}
}

func TestAndroidMixedPortRequiresExplicitChoice(t *testing.T) {
	c := Compiler{
		Capabilities: Capabilities{Platform: "android"},
		Validate:     func(context.Context, Object) error { return nil },
	}
	for _, tc := range []struct {
		name, profile string
		owned         []any
		want          float64
	}{
		{name: "legacy default", profile: "proxies: []", want: 0},
		{name: "profile opts in", profile: "mixed-port: 17890", want: 17890},
		{name: "user opts in", profile: "proxies: []", owned: []any{"clash.mixed-port"}, want: 7890},
	} {
		t.Run(tc.name, func(t *testing.T) {
			result := prepared(t, c, Input{
				Version: 1,
				Profile: &RawProfile{ID: "p", Text: tc.profile},
				Settings: Object{
					"patchClashConfig": Object{"mixed-port": 7890},
					"appSetting":       Object{"ownedSettings": tc.owned},
				},
			})
			if result.Config["mixed-port"] != tc.want {
				t.Fatalf("mixed port = %v, want %v", result.Config["mixed-port"], tc.want)
			}
		})
	}
}

func TestAndroidAccessControlModeDefaultsFromList(t *testing.T) {
	c := Compiler{
		Capabilities: Capabilities{Platform: "android"},
		Validate:     func(context.Context, Object) error { return nil },
	}
	for _, tc := range []struct {
		name   string
		access Object
		want   string
	}{
		{name: "reject list", access: Object{"enable": true, "rejectList": []any{"com.example.app"}}, want: "rejectSelected"},
		{name: "accept list", access: Object{"enable": true, "acceptList": []any{"com.example.app"}}, want: "acceptSelected"},
		{name: "no list", access: Object{"enable": true}, want: "rejectSelected"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			result := prepared(t, c, Input{
				Version: 1,
				Profile: &RawProfile{ID: "p", Text: "proxies: []"},
				Settings: Object{
					"vpnProps": Object{"accessControl": tc.access},
				},
			})
			access := object(object(result.CoreState["vpn-props"])["accessControl"])
			if access["mode"] != tc.want {
				t.Fatalf("mode = %v, want %s", access["mode"], tc.want)
			}
		})
	}
}

// TestGhostlaneProviders checks all 9 OlcRTC providers, auto-transport defaults,
// default system DNS, and MAX/VK credential rules.
func TestGhostlaneProviders(t *testing.T) {
	for _, tc := range []struct{ provider, defaultTransport, room, token string }{
		{"jitsi", "datachannel", "https://meet.example.org/room", ""},
		{"telemost", "datachannel", "https://telemost.yandex.ru/j/example", ""},
		{"wbstream", "datachannel", "https://wb.example/room", ""},
		{"salutejazz", "datachannel", "example:password", ""},
		{"vkcalls", "vp8channel", "https://vk.ru/call/join/example", ""},
		{"mtslink", "vp8channel", "https://my.mts-link.ru/j/owner/event", ""},
		{"max", "datachannel", "https://max.ru/joincall/example", "test-token"},
		{"dion", "vp8channel", "https://dion.vc/event/example", ""},
		{"ktalk", "datachannel", "https://space.ktalk.ru/example", ""},
	} {
		t.Run(tc.provider, func(t *testing.T) {
			raw := Object{"name": "Olc", "type": "olcrtc", "provider": tc.provider, "room": tc.room,
				"encryption-key": strings.Repeat("a", 64)}
			if tc.token != "" {
				raw["provider-token"] = tc.token
			}
			compile := func(raw Object) ([]Node, error) {
				return (&ExternalCompiler{}).Compile(context.Background(), Object{"proxies": []any{raw}}, defaults())
			}
			// Omitting both transport and dns-server should pick provider defaults.
			nodes, err := compile(raw)
			if err != nil || len(nodes) != 1 {
				t.Fatalf("compile %s: nodes=%d error=%v", tc.provider, len(nodes), err)
			}
			var native Object
			for _, content := range nodes[0].Files {
				if err := json.Unmarshal([]byte(content), &native); err != nil {
					t.Fatal(err)
				}
			}
			if native["mode"] != "cnc" || object(native["auth"])["provider"] != tc.provider ||
				object(native["room"])["id"] != tc.room ||
				object(native["net"])["transport"] != tc.defaultTransport ||
				object(native["net"])["dns"] != "@flclashm-system-dns@" ||
				nodes[0].Metadata["depends-on-system-dns"] != "true" ||
				object(native["socks"])["host"] != "127.0.0.1" || native["udp"] != nil || native["route"] != nil {
				t.Fatalf("unexpected runtime config: %#v", native)
			}
			if tc.provider == "salutejazz" || tc.provider == "max" || tc.provider == "ktalk" || tc.provider == "mtslink" || tc.provider == "dion" || tc.provider == "vkcalls" {
				raw["transport"] = "seichannel"
				if _, err := compile(raw); err == nil {
					t.Fatal("accepted unsupported provider/transport pair")
				}
				delete(raw, "transport")
			}
			if tc.provider == "vkcalls" {
				raw["transport"] = "videochannel"
				if _, err := compile(raw); err != nil {
					t.Fatalf("vkcalls videochannel rejected: %v", err)
				}
				delete(raw, "transport")
			}
			if tc.provider == "max" {
				delete(raw, "provider-token")
				if _, err := compile(raw); err == nil {
					t.Fatal("accepted MAX without a provider token")
				}
			}
		})
	}
}

// TestVKCallsRejectsProviderToken protects VK Calls' guest-only login contract.
func TestVKCallsRejectsProviderToken(t *testing.T) {
	for _, transport := range []string{"vp8channel", "videochannel"} {
		t.Run(transport, func(t *testing.T) {
			for _, token := range []string{"test-token", " ", ""} {
				config := mustProfile(t, `proxies: [{name: VK, type: olcrtc, provider: vkcalls,
room: 'https://vk.ru/call/join/example', encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'}]`)
				raw := object(list(config["proxies"])[0])
				raw["transport"] = transport
				raw["provider-token"] = token
				_, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
				if err == nil || !strings.Contains(err.Error(), "provider-token") {
					t.Fatalf("expected provider-token rejection, got %v", err)
				}
			}
		})
	}
}

func TestExternalSecurityAndRemovedFieldsValidation(t *testing.T) {
	invalidNodes := map[string]string{
		"naiveproxy udp":              `{name: N, type: naiveproxy, server: example.com, port: 443, username: u, password: p, udp: true}`,
		"naiveproxy udp false":        `{name: N, type: naiveproxy, server: example.com, port: 443, username: u, password: p, udp: false}`,
		"naiveproxy tunnel-timeout":   `{name: N, type: naiveproxy, server: example.com, port: 443, username: u, password: p, tunnel-timeout: 10m}`,
		"naiveproxy connectivity":     `{name: N, type: naiveproxy, server: example.com, port: 443, username: u, password: p, connectivity-check: {required: true}}`,
		"naiveproxy always-on":        `{name: N, type: naiveproxy, server: example.com, port: 443, username: u, password: p, always-on: true}`,
		"byedpi always-on":            `{name: B, type: byedpi, always-on: true}`,
		"byedpi mode":                 `{name: B, type: byedpi, mode: manual, strategy: '-d1'}`,
		"byedpi legacy args":          `{name: B, type: byedpi, args: '-d1'}`,
		"byedpi strategy+strategies":  `{name: B, type: byedpi, strategy: '-d1', strategies: ['-d2']}`,
		"byedpi strategy+test-urls":   `{name: B, type: byedpi, strategy: '-d1', test-urls: ['https://example.com']}`,
		"byedpi manual sni token":     `{name: B, type: byedpi, strategy: '-n {sni} -d1'}`,
		"byedpi empty test-urls":      `{name: B, type: byedpi, test-urls: []}`,
		"byedpi empty sni":            `{name: B, type: byedpi, sni: ''}`,
		"byedpi untrimmed sni":        `{name: B, type: byedpi, sni: ' google.com '}`,
		"byedpi empty test-dns":       `{name: B, type: byedpi, test-dns: ''}`,
		"byedpi untrimmed test-dns":   `{name: B, type: byedpi, test-dns: ' system '}`,
		"byedpi strategy-test":        `{name: B, type: byedpi, strategy-test: {sni: google.com}}`,
		"byedpi strategy-selection":   `{name: B, type: byedpi, strategy-selection: {retry-after: 5m}}`,
		"byedpi connectivity-check":   `{name: B, type: byedpi, connectivity-check: {required: false}}`,
		"olcrtc provider none":        `{name: O, type: olcrtc, provider: none, engine: livekit, engine-url: 'https://example.com', engine-token: t, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'}`,
		"olcrtc udp":                  `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', udp: false}`,
		"olcrtc activation":           `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', activation: auto}`,
		"olcrtc connectivity-check":   `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', connectivity-check: {required: false}}`,
		"olcrtc legacy mode cnc":      `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', mode: cnc}`,
		"olcrtc listen":               `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', listen: '127.0.0.1:1080'}`,
		"olcrtc socks":                `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', socks: {host: '127.0.0.1', port: 1080}}`,
		"olcrtc hostname dns":         `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', dns-server: 'dns.google:53'}`,
		"olcrtc empty dns":            `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', dns-server: ''}`,
		"olcrtc untrimmed dns":        `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', dns-server: ' 1.1.1.1 '}`,
		"olcrtc empty room-channel":   `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', room-channel: ''}`,
		"olcrtc empty provider-token": `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', provider-token: ''}`,
		"olcrtc qr fragment too big":  `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', transport: videochannel, transport-options: {fragment-size: 2954}}`,
		"olcrtc legacy auth section":  `{name: O, type: olcrtc, auth: {provider: jitsi}, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'}`,
		"olcrtc bitrate":              `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', transport: videochannel, transport-options: {bitrate: '2M'}}`,
		"olcrtc liveness":             `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', liveness: {interval: 10s}}`,
		"olcrtc debug":                `{name: O, type: olcrtc, provider: jitsi, room: r, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', debug: true}`,
		"stormdns listen-port":        `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, listen-port: 1}`,
		"stormdns udp":                `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, udp: false}`,
		"stormdns activation":         `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, activation: always}`,
		"stormdns connectivity-check": `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, connectivity-check: {required: false}}`,
		"stormdns arq":                `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, arq: {window: 100}}`,
		"stormdns ping":               `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, ping: {cold-interval: 1s}}`,
		"stormdns runtime":            `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, runtime: {workers: 4}}`,
		"stormdns mtu":                `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, mtu: {upload: {min: 100}}}`,
		"stormdns resolver-policy":    `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, resolver-policy: {refresh: 1h}}`,
		"stormdns startup block":      `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, startup: {mode: cached}}`,
		"stormdns oversized cidr":     `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, resolvers: [10.0.0.0/8]}`,
		"stormdns empty resolvers":    `{name: S, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, resolvers: []}`,
		"stormdns untrimmed key":      `{name: S, type: stormdns, domains: [example.com], encryption: chacha20, encryption-key: ' secret '}`,
		"qwdtt activation":            `{name: Q, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, activation: always}`,
		"qwdtt connectivity-check":    `{name: Q, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, connectivity-check: {required: false}}`,
	}
	for name, source := range invalidNodes {
		t.Run(name, func(t *testing.T) {
			config := mustProfile(t, "proxies: ["+source+"]")
			if _, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults()); err == nil {
				t.Errorf("accepted invalid config: %s", source)
			}
		})
	}
	for _, address := range []string{"https://127.0.0.1/a", "https://[::1]/a", "http://example.com/list", "https://u:p@example.com/list", "https://example.com/a#b", "https://192.0.2.1/a"} {
		if err := publicListURL(address); err == nil {
			t.Errorf("unsafe list accepted %s", address)
		}
	}
	for _, strategy := range []string{"--ip 0.0.0.0 -d1", "-p1234 -d1", "-l/tmp/log -d1", "-d1 --unknown", "-d1; touch /tmp/pwned"} {
		if _, err := CLIArguments(strategy, "args"); err == nil {
			t.Errorf("unsafe argv accepted %s", strategy)
		}
	}
	if _, err := CLIArguments(ByeDPIFallback, "fallbackArgs"); err != nil {
		t.Fatalf("bundled fallback rejected %v", err)
	}
}

func TestHeavyNodesAlwaysOnOption(t *testing.T) {
	config := mustProfile(t, `
proxies:
  - name: OlcDefault
    type: olcrtc
    provider: jitsi
    room: https://meet.example.org/r1
    encryption-key: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  - name: OlcAlways
    type: olcrtc
    provider: jitsi
    room: https://meet.example.org/r2
    encryption-key: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    always-on: true
  - name: StormAlways
    type: stormdns
    domains: [v.example.com]
    encryption: chacha20
    encryption-key: secret
    always-on: true
  - name: QwdttAlways
    type: qwdtt
    server: vpn.example.com
    port: 56003
    password: secret
    always-on: true
`)
	nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
	if err != nil {
		t.Fatalf("compile failed: %v", err)
	}
	if len(nodes) != 4 {
		t.Fatalf("expected 4 nodes, got %d", len(nodes))
	}
	if nodes[0].AlwaysOn {
		t.Fatalf("OlcDefault should default AlwaysOn=false")
	}
	for _, n := range nodes[1:] {
		if !n.AlwaysOn {
			t.Fatalf("%s should have AlwaysOn=true", n.Name)
		}
	}
}

func TestResolverExpansionAndOrdering(t *testing.T) {
	config := mustProfile(t, "proxies: [{name: Storm, type: stormdns, domains: [example.com], encryption: none, encryption-key: k, resolvers: ['system', '1.1.1.0/30', '1.1.1.1:5353', '[2001:4860::1]:5353']}]\n")
	nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
	if err != nil {
		t.Fatal(err)
	}
	body := nodes[0].Files["built-in-proxies/stormdns/"+nodes[0].ID+"/client_resolvers.template"]
	if body != "# @flclashm:system-dns\n1.1.1.1\n1.1.1.2\n[2001:4860::1]:5353\n" {
		t.Fatalf("dedup/order: %s", body)
	}
	for _, tc := range []struct {
		literal string
		count   int
	}{{"10.0.0.0/16", 65534}, {"2001:4860::/112", 65535}, {"1.1.1.0/31", 2}, {"::/128", 1}} {
		entries, err := expandResolverLiteral(tc.literal)
		if err != nil || len(entries) != tc.count {
			t.Errorf("%s: %d %v", tc.literal, len(entries), err)
		}
	}
}

func TestLegacyYAMLScalarRules(t *testing.T) {
	cases := []struct {
		source   string
		expected any
	}{{"0443", int64(443)}, {"0o443", int64(291)}, {"0x1bb", int64(443)}, {"2026-10-18", "2026-10-18"}, {"1_000", "1_000"}, {"0b10", "0b10"}, {"on", "on"}, {"yes", "yes"}, {"1e3", float64(1000)}, {"!!str 0443", "0443"}, {"!!int 0443", int64(443)}}
	for _, tt := range cases {
		got := mustProfile(t, "value: "+tt.source)["value"]
		if !reflect.DeepEqual(got, tt.expected) {
			t.Errorf("%s -> %T %v, expected %T %v", tt.source, got, got, tt.expected, tt.expected)
		}
	}
	if _, err := ParseProfile("value: !!timestamp 2026-10-18"); err == nil {
		t.Fatal("undefined legacy tag accepted")
	}
}

func TestByeDPIFlatAutoOptionsAndFallback(t *testing.T) {
	t.Run("minimal auto uses builtin fallback", func(t *testing.T) {
		config := mustProfile(t, `proxies: [{name: Bye, type: byedpi}]`)
		nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
		if err != nil || len(nodes) != 1 {
			t.Fatalf("compile minimal byedpi: nodes=%d err=%v", len(nodes), err)
		}
		var native Object
		_ = json.Unmarshal([]byte(nodes[0].Files["built-in-proxies/byedpi/"+nodes[0].ID+"/config.json"]), &native)
		if native["mode"] != "auto" || native["fallbackArgs"] != ByeDPIFallback {
			t.Fatalf("unexpected defaults: %#v", native)
		}
		testCfg := object(native["strategyTest"])
		if testCfg["sni"] != "google.com" || testCfg["resolver"] != DefaultByeDPIDoHResolvers[0] || testCfg["concurrency"] != float64(16) {
			t.Fatalf("unexpected strategyTest: %#v", testCfg)
		}
		if gotResolvers := list(testCfg["resolvers"]); len(gotResolvers) != len(DefaultByeDPIDoHResolvers) {
			t.Fatalf("unexpected default resolvers: %#v", gotResolvers)
		}
		if gotURLs := list(testCfg["urls"]); len(gotURLs) != 32 {
			t.Fatalf("default youtube+googlevideo presets expanded to %d URLs, want 32", len(gotURLs))
		}
		sel := object(native["selection"])
		if sel["foreground-timeout"] != float64(0) || sel["background"] != true {
			t.Fatalf("unexpected selection defaults: %#v", sel)
		}
	})
	t.Run("custom strategies use first entry as fallback", func(t *testing.T) {
		config := mustProfile(t, `proxies: [{name: Bye, type: byedpi, strategies: ['-d1', '-d2'], test-urls: ['https://example.com/204'], sni: example.org, test-dns: SYSTEM}]`)
		nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
		if err != nil || len(nodes) != 1 {
			t.Fatalf("compile custom byedpi: nodes=%d err=%v", len(nodes), err)
		}
		var native Object
		_ = json.Unmarshal([]byte(nodes[0].Files["built-in-proxies/byedpi/"+nodes[0].ID+"/config.json"]), &native)
		if native["fallbackArgs"] != "-d1" {
			t.Fatalf("custom strategies fallback = %v, want -d1", native["fallbackArgs"])
		}
		testCfg := object(native["strategyTest"])
		if testCfg["sni"] != "example.org" || testCfg["resolver"] != "system" {
			t.Fatalf("unexpected custom strategyTest: %#v", testCfg)
		}
	})
	t.Run("byedpi rejects old dns-server field and manual+test-dns mix", func(t *testing.T) {
		for _, source := range []string{
			`proxies: [{name: Bye, type: byedpi, dns-server: system}]`,
			`proxies: [{name: Bye, type: byedpi, strategy: '-d1', test-dns: system}]`,
			`proxies: [{name: Bye, type: byedpi, test-urls: ['builtin:unknown']}]`,
			`proxies: [{name: Bye, type: byedpi, test-dns: []}]`,
		} {
			if _, err := (&ExternalCompiler{}).Compile(context.Background(), mustProfile(t, source), defaults()); err == nil {
				t.Fatalf("invalid byedpi config accepted: %s", source)
			}
		}
	})
	t.Run("byedpi presets combine and profile DoH precedes built-in DoH", func(t *testing.T) {
		for _, preset := range []string{"youtube", "googlevideo", "discord", "social", "telegram", "cloudflare", "general"} {
			cfg := mustProfile(t, `proxies: [{name: Bye, type: byedpi, test-urls: ['builtin:`+preset+`']}]`)
			nodes, err := (&ExternalCompiler{}).Compile(context.Background(), cfg, defaults())
			if err != nil || len(nodes) != 1 {
				t.Fatalf("preset %s failed: nodes=%d err=%v", preset, len(nodes), err)
			}
			var native Object
			_ = json.Unmarshal([]byte(nodes[0].Files["built-in-proxies/byedpi/"+nodes[0].ID+"/config.json"]), &native)
			if len(list(object(native["strategyTest"])["urls"])) == 0 {
				t.Fatalf("preset %s expanded to empty URLs", preset)
			}
		}
		cfg := mustProfile(t, `
dns:
  enable: true
  nameserver:
    - https://dns.quad9.net/dns-query
    - https://1.1.1.1/dns-query#PROXY
    - tls://8.8.8.8
    - system://
  fallback:
    - https://1.1.1.1/dns-query
proxies:
  - name: Bye
    type: byedpi
    test-urls:
      - builtin:cloudflare
      - https://example.com/custom
`)
		nodes, err := (&ExternalCompiler{}).Compile(context.Background(), cfg, defaults())
		if err != nil || len(nodes) != 1 {
			t.Fatalf("compile profile DoH byedpi: %v", err)
		}
		var native Object
		_ = json.Unmarshal([]byte(nodes[0].Files["built-in-proxies/byedpi/"+nodes[0].ID+"/config.json"]), &native)
		testCfg := object(native["strategyTest"])
		urls := list(testCfg["urls"])
		if len(urls) != 5 || urls[len(urls)-1] != "https://example.com/custom" {
			t.Fatalf("unexpected combined test-urls: %#v", urls)
		}
		wantResolvers := []any{
			"https://dns.quad9.net/dns-query",
			"https://1.1.1.1/dns-query",
			"https://9.9.9.9/dns-query",
			"https://8.8.8.8/dns-query",
		}
		if !reflect.DeepEqual(list(testCfg["resolvers"]), wantResolvers) {
			t.Fatalf("resolvers = %#v, want %#v", testCfg["resolvers"], wantResolvers)
		}
	})
	t.Run("byedpi explicit test-dns list appends built-in fallbacks without duplicates", func(t *testing.T) {
		cfg := mustProfile(t, `proxies: [{name: Bye, type: byedpi, test-dns: ['https://dns.adguard-dns.com/dns-query', 'https://1.1.1.1/dns-query']}]`)
		nodes, err := (&ExternalCompiler{}).Compile(context.Background(), cfg, defaults())
		if err != nil {
			t.Fatal(err)
		}
		var native Object
		_ = json.Unmarshal([]byte(nodes[0].Files["built-in-proxies/byedpi/"+nodes[0].ID+"/config.json"]), &native)
		want := []any{
			"https://dns.adguard-dns.com/dns-query",
			"https://1.1.1.1/dns-query",
			"https://9.9.9.9/dns-query",
			"https://8.8.8.8/dns-query",
		}
		if got := list(object(native["strategyTest"])["resolvers"]); !reflect.DeepEqual(got, want) {
			t.Fatalf("resolvers = %#v, want %#v", got, want)
		}
	})
	t.Run("byedpi full Compiler.Compile ignores default_patch Chinese DoH when profile omits dns", func(t *testing.T) {
		c := Compiler{
			Capabilities: Capabilities{Platform: "android", HomeDir: t.TempDir(), ProfilesDir: t.TempDir()},
			Nodes:        &ExternalCompiler{},
			Validate:     func(context.Context, Object) error { return nil },
		}
		raw, _ := json.Marshal(Input{
			Version:  1,
			Profile:  &RawProfile{ID: "p", Text: "proxies:\n  - {name: Bye, type: byedpi}\nrules: [MATCH, Bye]\n"},
			Settings: Object{},
		})
		res, err := c.prepare(context.Background(), raw)
		if err != nil || len(res.Nodes) != 1 {
			t.Fatalf("prepare failed: %v", err)
		}
		var native Object
		_ = json.Unmarshal([]byte(res.Nodes[0].Files["built-in-proxies/byedpi/"+res.Nodes[0].ID+"/config.json"]), &native)
		want := []any{"https://9.9.9.9/dns-query", "https://1.1.1.1/dns-query", "https://8.8.8.8/dns-query"}
		if got := list(object(native["strategyTest"])["resolvers"]); !reflect.DeepEqual(got, want) {
			t.Fatalf("default_patch DoH leaked into byedpi resolvers: %#v", got)
		}
	})
	t.Run("byedpi trims test-urls and aligns effectiveUserDoH with DNS overrides", func(t *testing.T) {
		c := Compiler{
			Capabilities: Capabilities{Platform: "android", HomeDir: t.TempDir(), ProfilesDir: t.TempDir()},
			Nodes:        &ExternalCompiler{},
			Validate:     func(context.Context, Object) error { return nil },
		}
		profileText := "dns:\n  enable: true\n  nameserver: [https://dns.quad9.net/dns-query]\n  fallback: [https://dns.adguard-dns.com/dns-query]\nproxies:\n  - name: Bye\n    type: byedpi\n    test-urls: [' https://example.com/ ', ' builtin:cloudflare ']\nrules: [MATCH, Bye]\n"

		// overrideDns=true with only nameserver must NOT inherit profile fallback.
		rawOverride, _ := json.Marshal(Input{
			Version: 1,
			Profile: &RawProfile{ID: "p1", Text: profileText},
			Settings: Object{
				"overrideDns": true,
				"patchClashConfig": Object{
					"dns": Object{
						"nameserver": []any{"https://cloudflare-dns.com/dns-query"},
					},
				},
			},
		})
		res1, err := c.prepare(context.Background(), rawOverride)
		if err != nil || len(res1.Nodes) != 1 {
			t.Fatalf("prepare overrideDns failed: %v", err)
		}
		var native1 Object
		_ = json.Unmarshal([]byte(res1.Nodes[0].Files["built-in-proxies/byedpi/"+res1.Nodes[0].ID+"/config.json"]), &native1)
		want1 := []any{
			"https://cloudflare-dns.com/dns-query",
			"https://9.9.9.9/dns-query",
			"https://1.1.1.1/dns-query",
			"https://8.8.8.8/dns-query",
		}
		if got := list(object(native1["strategyTest"])["resolvers"]); !reflect.DeepEqual(got, want1) {
			t.Fatalf("overrideDns leaked profile fallback: got %#v, want %#v", got, want1)
		}
		if gotURLs := list(object(native1["strategyTest"])["urls"]); len(gotURLs) != 5 || gotURLs[0] != "https://example.com/" {
			t.Fatalf("trimmed test-urls failed: %#v", gotURLs)
		}

		// Key-based override with empty nameserver must preserve profile nameserver (matching selectedOverrides).
		rawKeyOverride, _ := json.Marshal(Input{
			Version: 1,
			Profile: &RawProfile{
				ID:   "p2",
				Text: profileText,
				Metadata: Object{
					"overrides": Object{
						"dns-override-keys": []any{"nameserver"},
						"dns":               Object{"nameserver": []any{}},
					},
				},
			},
			Settings: Object{},
		})
		res2, err := c.prepare(context.Background(), rawKeyOverride)
		if err != nil || len(res2.Nodes) != 1 {
			t.Fatalf("prepare empty nameserver override failed: %v", err)
		}
		var native2 Object
		_ = json.Unmarshal([]byte(res2.Nodes[0].Files["built-in-proxies/byedpi/"+res2.Nodes[0].ID+"/config.json"]), &native2)
		want2 := []any{
			"https://dns.quad9.net/dns-query",
			"https://dns.adguard-dns.com/dns-query",
			"https://9.9.9.9/dns-query",
			"https://1.1.1.1/dns-query",
			"https://8.8.8.8/dns-query",
		}
		if got := list(object(native2["strategyTest"])["resolvers"]); !reflect.DeepEqual(got, want2) {
			t.Fatalf("empty nameserver override dropped profile DoH: got %#v, want %#v", got, want2)
		}
	})
	t.Run("olcrtc accepts bare IPv4 and IPv6 dns-server with default port 53", func(t *testing.T) {
		for _, tc := range []struct{ input, want string }{
			{"1.1.1.1", "1.1.1.1:53"},
			{"2606:4700:4700::1111", "[2606:4700:4700::1111]:53"},
			{"[2606:4700:4700::1111]", "[2606:4700:4700::1111]:53"},
		} {
			config := mustProfile(t, `proxies: [{name: Olc, type: olcrtc, provider: jitsi, room: r, encryption-key: '`+strings.Repeat("a", 64)+`', dns-server: '`+tc.input+`'}]`)
			nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
			if err != nil || len(nodes) != 1 {
				t.Fatalf("compile olcrtc dns %s: nodes=%d err=%v", tc.input, len(nodes), err)
			}
			var native Object
			_ = json.Unmarshal([]byte(nodes[0].Files["built-in-proxies/olcrtc/"+nodes[0].ID+"/config.yaml"]), &native)
			if got := object(native["net"])["dns"]; got != tc.want {
				t.Fatalf("olcrtc dns %s -> %v, want %s", tc.input, got, tc.want)
			}
		}
	})
	t.Run("olcrtc accepts max QR fragment-size 2953", func(t *testing.T) {
		config := mustProfile(t, `proxies: [{name: Olc, type: olcrtc, provider: jitsi, room: r, encryption-key: '`+strings.Repeat("a", 64)+`', transport: videochannel, transport-options: {fragment-size: 2953}}]`)
		nodes, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
		if err != nil || len(nodes) != 1 {
			t.Fatalf("compile olcrtc max qr fragment-size: nodes=%d err=%v", len(nodes), err)
		}
	})
	t.Run("olcrtc forbidden fields report forbidden reason", func(t *testing.T) {
		for _, field := range []string{`listen: '127.0.0.1:1080'`, `socks: {}`, `mode: cnc`} {
			config := mustProfile(t, `proxies: [{name: Olc, type: olcrtc, provider: jitsi, room: r, encryption-key: '`+strings.Repeat("a", 64)+`', `+field+`}]`)
			_, err := (&ExternalCompiler{}).Compile(context.Background(), config, defaults())
			if err == nil || !strings.Contains(err.Error(), "is forbidden") {
				t.Fatalf("olcrtc %s -> %v, want forbidden error", field, err)
			}
		}
	})
}

func policyOrder(t *testing.T, c Compiler, input string) []string {
	t.Helper()
	result, err := c.prepare(context.Background(), backend.Input(input))
	if err != nil {
		t.Fatal(err)
	}
	// The payload encoding is what the engine reads in declaration order.
	raw, err := json.Marshal(result)
	if err != nil {
		t.Fatal(err)
	}
	return jsonKeyOrder(raw, "config", "dns", "nameserver-policy")
}

func TestSavedNameserverPolicyReplacesDefaultEntries(t *testing.T) {
	c := Compiler{Validate: func(context.Context, Object) error { return nil }}
	// The user deleted every default entry except one and added a new one.
	settings := `{"overrideDns":true,"patchClashConfig":{"dns":{"nameserver-policy":{"www.baidu.com":"114.114.114.114","+.corp.example":"10.0.0.1"},"ipv6":false}}}`
	got := policyOrder(t, c, `{"version":1,"profile":{"id":"p","text":"proxies: []\n"},"settings":`+settings+`}`)
	if !reflect.DeepEqual(got, []string{"www.baidu.com", "+.corp.example"}) {
		t.Fatal("deleted default nameserver-policy entries returned", got)
	}
	result, err := c.prepare(context.Background(), backend.Input(`{"version":1,"profile":{"id":"p","text":"proxies: []\n"},"settings":`+settings+`}`))
	if err != nil {
		t.Fatal(err)
	}
	dns := object(result.Config["dns"])
	// Structured sections still keep defaults for fields the user did not save.
	if dns["ipv6"] != false || dns["listen"] != "0.0.0.0:1053" {
		t.Fatal("dns defaults were not filled field by field", dns)
	}
	// Without a saved dictionary the defaults remain, in their declared order.
	got = policyOrder(t, c, `{"version":1,"profile":{"id":"p","text":"proxies: []\n"},"settings":{"overrideDns":true}}`)
	if !reflect.DeepEqual(got, []string{"www.baidu.com", "+.internal.crop.com", "geosite:cn"}) {
		t.Fatal("default nameserver-policy changed", got)
	}
}

func TestNameserverPolicyKeepsDeclarationOrder(t *testing.T) {
	c := Compiler{Validate: func(context.Context, Object) error { return nil }}
	profile := "dns:\n  enable: true\n  nameserver-policy:\n    'z.example': 10.0.0.2\n    '+.a.example': [10.0.0.1, 10.0.0.3]\n    'geosite:cn': system\n    'm.example': 10.0.0.4\nproxies: []\n"
	input, _ := json.Marshal(Input{Version: 1, Profile: &RawProfile{ID: "p", Text: profile}, Settings: Object{}})
	if got := policyOrder(t, c, string(input)); !reflect.DeepEqual(got, []string{"z.example", "+.a.example", "geosite:cn", "m.example"}) {
		t.Fatal("profile nameserver-policy order lost", got)
	}
	settings := `{"overrideDns":true,"patchClashConfig":{"dns":{"nameserver-policy":{"z.example":"10.0.0.2","geosite:cn":"system","a.example":"10.0.0.1, 10.0.0.3"}}}}`
	if got := policyOrder(t, c, `{"version":1,"profile":{"id":"p","text":"proxies: []\n"},"settings":`+settings+`}`); !reflect.DeepEqual(got, []string{"z.example", "geosite:cn", "a.example"}) {
		t.Fatal("saved nameserver-policy order lost", got)
	}
}

func TestNameserverPolicyOrderThroughYAMLMerge(t *testing.T) {
	c := Compiler{Validate: func(context.Context, Object) error { return nil }}
	for name, profile := range map[string]string{
		"inherited dns":        "<<: &base\n  dns:\n    enable: true\n    nameserver-policy: {z.example: 1.1.1.1, a.example: 8.8.8.8}\nproxies: []\n",
		"inherited policy":     "dns:\n  <<: &base\n    enable: true\n    nameserver-policy: {z.example: 1.1.1.1, a.example: 8.8.8.8}\nproxies: []\n",
		"last merge wins":      "dns:\n  enable: true\n  <<: [{nameserver-policy: {old.example: 9.9.9.9}}, {nameserver-policy: {z.example: 1.1.1.1, a.example: 8.8.8.8}}]\nproxies: []\n",
		"explicit policy wins": "dns:\n  enable: true\n  nameserver-policy: {z.example: 1.1.1.1, a.example: 8.8.8.8}\n  <<: {nameserver-policy: {old.example: 9.9.9.9}}\nproxies: []\n",
	} {
		t.Run(name, func(t *testing.T) {
			input, _ := json.Marshal(Input{Version: 1, Profile: &RawProfile{ID: "p", Text: profile}, Settings: Object{}})
			if got := policyOrder(t, c, string(input)); !reflect.DeepEqual(got, []string{"z.example", "a.example"}) {
				t.Fatal("YAML merge lost effective policy order", got)
			}
		})
	}
}

func TestLargeAnchorProfileIsAcceptedAndAliasBombRejected(t *testing.T) {
	var source strings.Builder
	source.WriteString("base: &all\n  type: select\n  proxies:\n")
	for i := range 2000 {
		fmt.Fprintf(&source, "    - proxy-%d\n", i)
	}
	source.WriteString("proxy-groups:\n")
	for i := range 100 {
		fmt.Fprintf(&source, "  - {<<: *all, name: group-%d}\n", i)
	}
	value, err := ParseProfile(source.String())
	if err != nil {
		t.Fatal("realistic anchor profile rejected:", err)
	}
	groups := list(value["proxy-groups"])
	if len(groups) != 100 || len(list(object(groups[99])["proxies"])) != 2000 || object(groups[99])["name"] != "group-99" {
		t.Fatal("anchor profile materialized incorrectly")
	}
	// Merged values are independent copies: compilation mutates them in place.
	object(groups[0])["lazy"] = true
	if _, shared := object(groups[1])["lazy"]; shared {
		t.Fatal("aliased values share storage")
	}
	bomb := "a: &a [x, x, x, x, x, x, x, x, x, x]\n"
	previous := "a"
	for _, name := range []string{"b", "c", "d", "e", "f", "g", "h", "i"} {
		bomb += name + ": &" + name + " [" + strings.TrimSuffix(strings.Repeat("*"+previous+", ", 10), ", ") + "]\n"
		previous = name
	}
	if _, err = ParseProfile(bomb); err == nil {
		t.Fatal("billion laughs profile accepted")
	}
}

func TestStormDNSCacheChangesWithWireFormat(t *testing.T) {
	compiler := &ExternalCompiler{}
	raw := Object{"domains": []any{"tunnel.example.com"}, "encryption": "xor", "encryption-key": "a secret key", "resolvers": []any{"8.8.8.8"}}
	fingerprint := func() string {
		t.Helper()
		node := Node{ID: "stormdns-test", Port: 36200, Metadata: map[string]string{}, Files: map[string]string{}}
		if err := compiler.buildStormDNS(context.Background(), raw, &node, "test-user", "test-password"); err != nil {
			t.Fatal(err)
		}
		return node.Metadata["cache-fingerprint"]
	}
	initial := fingerprint()
	raw["encryption"] = "chacha20"
	if fingerprint() == initial {
		t.Fatal("encryption change reused MTU cache")
	}
	changed := fingerprint()
	raw["encryption-key"] = "another secret key"
	if fingerprint() == changed {
		t.Fatal("server key change reused MTU cache")
	}
}

func TestPreparationFailureKeepsTimeoutAndCancellationCodes(t *testing.T) {
	for _, tc := range []struct {
		name  string
		cause error
		code  string
	}{
		{"timeout", context.DeadlineExceeded, "timeout"},
		{"cancelled", context.Canceled, backend.ErrorCodeCancelled},
		{"invalid", errors.New("invalid profile"), "profile_invalid"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c := Compiler{Validate: func(context.Context, Object) error { return tc.cause }}
			raw, _ := json.Marshal(Input{Version: 1, Profile: &RawProfile{ID: "p", Text: "rules: ['MATCH,DIRECT']"}, Settings: Object{}})
			_, err := c.Compile(context.Background(), raw, 1)
			if !errors.Is(err, tc.cause) || backend.ErrorCode(err) != tc.code {
				t.Fatalf("wrong preparation error: code=%s err=%v", backend.ErrorCode(err), err)
			}
		})
	}
}

func TestExtractExcludeSSIDsKeepsExactNames(t *testing.T) {
	got := extractExcludeSSIDs([]any{" Home ", "Home", "", " Home ", 7})
	if !reflect.DeepEqual(got, []string{" Home ", "Home"}) {
		t.Fatalf("excluded SSIDs = %q", got)
	}
}

func TestExtractSuspendRulesKeepsExactSSID(t *testing.T) {
	got := extractSuspendRules([]any{
		map[string]any{"action": "suspend", "ssid": " Home "},
		map[string]any{"action": "suspend", "transport": "cellular", "enabled": false},
		"broken",
	})
	if !reflect.DeepEqual(got, []SuspendRule{{Transport: "wifi", SSID: " Home "}}) {
		t.Fatalf("suspend rules = %+v", got)
	}
}
