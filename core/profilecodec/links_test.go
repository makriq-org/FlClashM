package profilecodec

import (
	"encoding/base64"
	"fmt"
	"strings"
	"testing"
)

func lookupField(proxy map[string]any, path string) any {
	var value any = proxy
	for _, key := range strings.Split(path, ".") {
		mapping, ok := value.(map[string]any)
		if !ok {
			return nil
		}
		value = mapping[key]
	}
	return value
}

func TestShareLinksReadBackThroughTheConverter(t *testing.T) {
	cases := []struct {
		proxy  map[string]any
		prefix string
		want   map[string]string
	}{
		{
			proxy: map[string]any{
				"name": "ss node", "type": "ss", "server": "a.example", "port": 8388,
				"cipher": "aes-256-gcm", "password": "p@ss:word", "udp-over-tcp": true,
				"plugin": "obfs", "plugin-opts": map[string]any{"mode": "tls", "host": "cdn.example"},
			},
			prefix: "ss://aes-256-gcm:p%40ss%3Aword@a.example:8388",
			want: map[string]string{
				"name": "ss node", "server": "a.example", "port": "8388",
				"cipher": "aes-256-gcm", "password": "p@ss:word", "udp-over-tcp": "true",
				"plugin": "obfs", "plugin-opts.mode": "tls", "plugin-opts.host": "cdn.example",
			},
		},
		{
			proxy: map[string]any{
				"name": "ss 2022", "type": "ss", "server": "2001:db8::1", "port": 443,
				"cipher": "2022-blake3-aes-128-gcm", "password": "AAAAAAAAAAAAAAAAAAAAAA==",
			},
			want: map[string]string{
				"server": "2001:db8::1", "cipher": "2022-blake3-aes-128-gcm",
				"password": "AAAAAAAAAAAAAAAAAAAAAA==",
			},
		},
		{
			proxy: map[string]any{
				"name": "ssr", "type": "ssr", "server": "b.example", "port": 443,
				"cipher": "chacha20-ietf", "password": "secret", "obfs": "tls1.2_ticket_auth",
				"protocol": "auth_aes128_md5", "obfs-param": "obfs.example", "protocol-param": "1:p",
			},
			want: map[string]string{
				"name": "ssr", "server": "b.example", "port": "443", "cipher": "chacha20-ietf",
				"password": "secret", "obfs": "tls1.2_ticket_auth", "protocol": "auth_aes128_md5",
				"obfs-param": "obfs.example", "protocol-param": "1:p",
			},
		},
		{
			proxy: map[string]any{
				"name": "vmess ws", "type": "vmess", "server": "c.example", "port": 443,
				"uuid": "b831381d-6324-4d53-ad4f-8cda48b30811", "alterId": 64, "cipher": "auto",
				"tls": true, "servername": "sni.example", "network": "ws",
				"ws-opts": map[string]any{
					"path": "/ray", "headers": map[string]any{"Host": "host.example"},
					"max-early-data": 2048,
				},
			},
			prefix: "vmess://eyJ",
			want: map[string]string{
				"name": "vmess ws", "server": "c.example", "port": "443",
				"uuid": "b831381d-6324-4d53-ad4f-8cda48b30811", "alterId": "64", "cipher": "auto",
				"tls": "true", "servername": "sni.example", "network": "ws",
				"ws-opts.path": "/ray", "ws-opts.headers.Host": "host.example",
				"ws-opts.max-early-data": "2048",
			},
		},
		{
			proxy: map[string]any{
				"name": "vmess grpc", "type": "vmess", "server": "c.example", "port": "443",
				"uuid": "u", "cipher": "aes-128-gcm", "network": "grpc",
				"grpc-opts": map[string]any{"grpc-service-name": "svc"},
			},
			prefix: "vmess://u@c.example:443?",
			want: map[string]string{
				"network": "grpc", "grpc-opts.grpc-service-name": "svc", "tls": "<nil>",
				"alterId": "0", "cipher": "aes-128-gcm",
			},
		},
		{
			proxy: map[string]any{
				"name": "vmess aead ws", "type": "vmess", "server": "c.example", "port": 443,
				"uuid": "u", "alterId": 0, "cipher": "auto", "tls": true,
				"servername": "sni.example", "client-fingerprint": "chrome", "network": "ws",
				"ws-opts": map[string]any{
					"path": "/ray", "headers": map[string]any{"Host": "host.example"},
				},
			},
			prefix: "vmess://u@c.example:443?",
			want: map[string]string{
				"name": "vmess aead ws", "cipher": "auto", "tls": "true",
				"servername": "sni.example", "client-fingerprint": "chrome", "network": "ws",
				"ws-opts.path": "/ray", "ws-opts.headers.Host": "host.example",
			},
		},
		{
			proxy: map[string]any{
				"name": "vless reality", "type": "vless", "server": "d.example", "port": 443,
				"uuid": "u-1", "flow": "xtls-rprx-vision", "tls": true, "servername": "www.example",
				"client-fingerprint": "firefox", "network": "tcp",
				"reality-opts": map[string]any{"public-key": "pk", "short-id": "ab"},
			},
			want: map[string]string{
				"name": "vless reality", "uuid": "u-1", "flow": "xtls-rprx-vision", "tls": "true",
				"servername": "www.example", "client-fingerprint": "firefox", "network": "tcp",
				"reality-opts.public-key": "pk", "reality-opts.short-id": "ab", "xudp": "<nil>",
			},
		},
		{
			proxy: map[string]any{
				"name": "vless h2", "type": "vless", "server": "d.example", "port": 443,
				"uuid": "u-2", "xudp": true, "network": "h2",
				"h2-opts": map[string]any{"path": "/h2", "host": []any{"h2.example"}},
			},
			want: map[string]string{
				"network": "h2", "h2-opts.path": "/h2", "h2-opts.host": "[h2.example]", "xudp": "true",
			},
		},
		{
			proxy: map[string]any{
				"name": "trojan", "type": "trojan", "server": "e.example", "port": 443,
				"password": "pass word", "sni": "sni.example", "skip-cert-verify": true,
				"alpn": []any{"h2", "http/1.1"}, "network": "grpc",
				"grpc-opts": map[string]any{"grpc-service-name": "g"},
			},
			want: map[string]string{
				"name": "trojan", "password": "pass word", "sni": "sni.example",
				"skip-cert-verify": "true", "alpn": "[h2 http/1.1]", "network": "grpc",
				"grpc-opts.grpc-service-name": "g",
			},
		},
		{
			proxy: map[string]any{
				"name": "trojan ws", "type": "trojan", "server": "e.example", "port": 443,
				"password": "p", "network": "ws", "ws-opts": map[string]any{"path": "/ws"},
			},
			want: map[string]string{"network": "ws", "ws-opts.path": "/ws"},
		},
		{
			proxy: map[string]any{
				"name": "hy", "type": "hysteria", "server": "f.example", "port": 443,
				"auth-str": "token", "up": "30 Mbps", "down": "200 Mbps", "sni": "hy.example",
				"protocol": "udp", "obfs": "o",
			},
			want: map[string]string{
				"auth_str": "token", "up": "30 Mbps", "down": "200 Mbps", "sni": "hy.example",
				"protocol": "udp", "obfs": "o",
			},
		},
		{
			proxy: map[string]any{
				"name": "hy2", "type": "hysteria2", "server": "g.example", "port": 443,
				"ports": "443,20000-30000", "password": "pw", "obfs": "salamander",
				"obfs-password": "op", "sni": "hy2.example", "skip-cert-verify": true,
			},
			want: map[string]string{
				"name": "hy2", "port": "443", "ports": "443,20000-30000", "password": "pw",
				"obfs": "salamander", "obfs-password": "op", "sni": "hy2.example",
				"skip-cert-verify": "true",
			},
		},
		{
			proxy: map[string]any{
				"name": "tuic", "type": "tuic", "server": "h.example", "port": 443,
				"uuid": "u-3", "password": "pw", "congestion-controller": "bbr",
				"udp-relay-mode": "quic", "alpn": []string{"h3"},
			},
			want: map[string]string{
				"uuid": "u-3", "password": "pw", "congestion-controller": "bbr",
				"udp-relay-mode": "quic", "alpn": "[h3]",
			},
		},
		{
			proxy: map[string]any{
				"name": "socks", "type": "socks5", "server": "i.example", "port": 1080,
				"username": "me", "password": "secret",
			},
			want: map[string]string{
				"name": "socks", "type": "socks5", "username": "me", "password": "secret",
			},
		},
		{
			proxy: map[string]any{
				"name": "https", "type": "http", "server": "j.example", "port": 443,
				"username": "test", "tls": true,
			},
			want: map[string]string{
				"type": "http", "username": "test", "password": "", "tls": "true",
			},
		},
		{
			proxy: map[string]any{
				"name": "anytls", "type": "anytls", "server": "k.example", "port": 443,
				"password": "pw", "sni": "a.example", "skip-cert-verify": true,
			},
			want: map[string]string{
				"name": "anytls", "password": "pw", "sni": "a.example", "skip-cert-verify": "true",
			},
		},
		{
			proxy: map[string]any{
				"name": "mieru", "type": "mieru", "server": "l.example", "port": 2999,
				"transport": "TCP", "username": "u", "password": "p", "multiplexing": "MULTIPLEXING_LOW",
			},
			want: map[string]string{
				"name": "mieru:2999/TCP", "port": "2999", "transport": "TCP", "username": "u",
				"password": "p", "multiplexing": "MULTIPLEXING_LOW",
			},
		},
	}

	for _, tc := range cases {
		name, _ := tc.proxy["name"].(string)
		t.Run(name, func(t *testing.T) {
			links := EncodeLinks([]map[string]any{tc.proxy})
			if !strings.HasPrefix(links[0], tc.prefix) {
				t.Errorf("link %q does not start with %q", links[0], tc.prefix)
			}
			proxies, err := decodeV2RaySubscription([]byte(links[0]))
			if err != nil || len(proxies) != 1 {
				t.Fatalf("link %q read back as %v, %v", links[0], proxies, err)
			}
			for path, want := range tc.want {
				if got := fmt.Sprint(lookupField(proxies[0], path)); got != want {
					t.Errorf("%s from %q = %q, want %q", path, links[0], got, want)
				}
			}
		})
	}
}

func TestShareLinksLeaveOutWhatNoLinkCarries(t *testing.T) {
	links := EncodeLinks([]map[string]any{
		{"name": "wg", "type": "wireguard", "server": "a.example", "port": 51820},
		{"name": "no server", "type": "ss", "cipher": "aes-128-gcm", "password": "p"},
		{"name": "ssr v6", "type": "ssr", "server": "2001:db8::1", "port": 443},
		{
			"name": "realm", "type": "hysteria2", "server": "a.example", "port": 443,
			"realm-opts": map[string]any{"enable": true},
		},
		{
			"name": "shadow-tls", "type": "ss", "server": "a.example", "port": 443,
			"cipher": "aes-128-gcm", "password": "p", "plugin": "shadow-tls",
			"plugin-opts": map[string]any{"host": "cdn.example", "password": "x"},
		},
		{
			"name": "trojan ws host", "type": "trojan", "server": "a.example", "port": 443,
			"password": "p", "network": "ws",
			"ws-opts": map[string]any{"path": "/ws", "headers": map[string]any{"Host": "cdn.example"}},
		},
	})
	for i, link := range links {
		if link != "" {
			t.Errorf("mapping %d encoded to %q", i, link)
		}
	}
}

func TestShareLinksCarryCredentialsALinkMustEscape(t *testing.T) {
	proxies := []map[string]any{
		{"name": "hy2", "type": "hysteria2", "server": "a.example", "port": 443, "password": "p@ss%41/?"},
		{"name": "socks", "type": "socks5", "server": "b.example", "port": 1080, "username": "me", "password": "p@ss"},
		{"name": "http", "type": "http", "server": "c.example", "port": 8080, "username": "me", "password": "a b?"},
	}
	links := EncodeLinks(proxies)
	results := DecodeLinks(links)

	for i, proxy := range proxies {
		if len(results[i]) != 1 {
			t.Fatalf("link %q read back as %v", links[i], results[i])
		}
		for _, key := range []string{"username", "password"} {
			if want, ok := proxy[key]; ok && results[i][0][key] != want {
				t.Errorf("%s from %q = %q, want %q", key, links[i], results[i][0][key], want)
			}
		}
	}
	unrepresentable := EncodeLinks([]map[string]any{
		{"name": "colon", "type": "socks5", "server": "d.example", "port": 1080, "username": "me", "password": "a:b"},
		{"name": "slash", "type": "socks5", "server": "d.example", "port": 1080, "username": "a b", "password": "x?y"},
	})
	for i, link := range unrepresentable {
		if link != "" {
			t.Errorf("credentials %d the converter cannot read back encoded to %q", i, link)
		}
	}
}

func TestDecodeShareLinksAnswersEveryLine(t *testing.T) {
	results := DecodeLinks([]string{
		"trojan://pw@a.example:443#one",
		"not a link",
		"socks5://b.example:1080#two",
	})
	if len(results) != 3 || len(results[0]) != 1 || len(results[1]) != 0 || len(results[2]) != 1 {
		t.Fatalf("results = %v", results)
	}
	if results[0][0]["name"] != "one" || results[2][0]["name"] != "two" {
		t.Errorf("names = %v, %v", results[0][0]["name"], results[2][0]["name"])
	}
}

func TestDecodeShareLinksEdgeCases(t *testing.T) {
	// Duplicate names use "-01" suffix and avoid colliding with existing suffixed names.
	dupSub := strings.Join([]string{
		"trojan://pw@a.example:443#A",
		"trojan://pw@b.example:443#A",
		"trojan://pw@c.example:443#A-01",
		"trojan://pw@d.example:443#A",
	}, "\n")
	proxies, err := decodeV2RaySubscription([]byte(dupSub))
	if err != nil || len(proxies) != 4 {
		t.Fatalf("duplicate names decoded as %v, %v", proxies, err)
	}
	seen := map[string]bool{}
	for _, p := range proxies {
		name, _ := p["name"].(string)
		if seen[name] {
			t.Fatalf("duplicate proxy name %q in %v", name, proxies)
		}
		seen[name] = true
	}
	if proxies[1]["name"] != "A-01" {
		t.Errorf("second duplicate name = %v, want A-01", proxies[1]["name"])
	}

	// XHTTP extra JSON preserves headers and options.
	xhttpLink := "vless://u@x.example:443?type=xhttp&path=%2Fp&extra=%7B%22headers%22%3A%7B%22X-Test%22%3A%22v%22%7D%2C%22noGRPCHeader%22%3Atrue%7D#xh"
	xhttpProxies, err := decodeV2RaySubscription([]byte(xhttpLink))
	if err != nil || len(xhttpProxies) != 1 {
		t.Fatalf("xhttp decoded as %v, %v", xhttpProxies, err)
	}
	if got := fmt.Sprint(lookupField(xhttpProxies[0], "xhttp-opts.headers.X-Test")); got != "v" {
		t.Errorf("xhttp-opts.headers.X-Test = %q, want v", got)
	}
	if got := fmt.Sprint(lookupField(xhttpProxies[0], "xhttp-opts.no-grpc-header")); got != "true" {
		t.Errorf("xhttp-opts.no-grpc-header = %q, want true", got)
	}

	// Base64-encoded VLESS host preserves User, query, and fragment.
	b64HostLink := "vless://u@ZXhhbXBsZS5jb206NDQz?security=tls&type=ws#node"
	b64Proxies, err := decodeV2RaySubscription([]byte(b64HostLink))
	if err != nil || len(b64Proxies) != 1 {
		t.Fatalf("b64 host decoded as %v, %v", b64Proxies, err)
	}
	for path, want := range map[string]string{
		"name":    "node",
		"uuid":    "u",
		"server":  "example.com",
		"port":    "443",
		"tls":     "true",
		"network": "ws",
	} {
		if got := fmt.Sprint(lookupField(b64Proxies[0], path)); got != want {
			t.Errorf("%s = %q, want %q", path, got, want)
		}
	}

	// Hysteria2+Realm URL-decodes token.
	realmLink := "hysteria2+realm://a%2Fb@realm.example/room?auth=p#r"
	realmProxies, err := decodeV2RaySubscription([]byte(realmLink))
	if err != nil || len(realmProxies) != 1 {
		t.Fatalf("realm decoded as %v, %v", realmProxies, err)
	}
	if got := fmt.Sprint(lookupField(realmProxies[0], "realm-opts.token")); got != "a/b" {
		t.Errorf("realm-opts.token = %q, want a/b", got)
	}

	// Malformed ss:// must not pollute duplicate name counters for subsequent valid links.
	badThenGood := "ss://not-valid-base64!!!#Shared\ntrojan://pw@good.example:443#Shared"
	cleanProxies, err := decodeV2RaySubscription([]byte(badThenGood))
	if err != nil || len(cleanProxies) != 1 || cleanProxies[0]["name"] != "Shared" {
		t.Fatalf("malformed ss polluted names: got %v, err=%v", cleanProxies, err)
	}

	// Empty-host / empty-port broken links must be skipped.
	for _, broken := range []string{"trojan://#empty", "tuic://#empty", "hysteria://#empty", "hy2://#empty", "ss://#empty"} {
		if got := DecodeLinks([]string{broken}); len(got[0]) != 0 {
			t.Fatalf("broken link %q decoded to %v, want empty", broken, got[0])
		}
	}

	// SSR with IPv6 host decodes cleanly.
	ssrBody := base64.RawURLEncoding.EncodeToString([]byte("[2001:db8::1]:443:origin:aes-256-cfb:plain:cGFzcw/?remarks=djY"))
	ssrProxies, err := decodeV2RaySubscription([]byte("ssr://" + ssrBody))
	if err != nil || len(ssrProxies) != 1 {
		t.Fatalf("ssr IPv6 decoded as %v, err=%v", ssrProxies, err)
	}
	if ssrProxies[0]["server"] != "2001:db8::1" || ssrProxies[0]["port"] != "443" || ssrProxies[0]["name"] != "v6" {
		t.Fatalf("ssr IPv6 fields = %v", ssrProxies[0])
	}

	// Hysteria2 with IPv6 host and port hopping decodes server, first port, and ports list,
	// and preserves ports on re-export via EncodeLinks.
	hy2V6 := "hy2://pw@[2001:db8::1]:443,8443-8450?sni=v6.example#hy2-v6"
	hy2Proxies, err := decodeV2RaySubscription([]byte(hy2V6))
	if err != nil || len(hy2Proxies) != 1 {
		t.Fatalf("hy2 IPv6 port hopping decoded as %v, err=%v", hy2Proxies, err)
	}
	if hy2Proxies[0]["server"] != "2001:db8::1" || hy2Proxies[0]["port"] != "443" || hy2Proxies[0]["ports"] != "443,8443-8450" {
		t.Fatalf("hy2 IPv6 fields = %v", hy2Proxies[0])
	}
	reencoded := EncodeLinks(hy2Proxies)
	if len(reencoded) != 1 || !strings.Contains(reencoded[0], "[2001:db8::1]:443,8443-8450") {
		t.Fatalf("hy2 IPv6 re-export lost ports: got %v", reencoded)
	}
	redecoded, err := decodeV2RaySubscription([]byte(reencoded[0]))
	if err != nil || len(redecoded) != 1 || redecoded[0]["ports"] != "443,8443-8450" || redecoded[0]["server"] != "2001:db8::1" {
		t.Fatalf("hy2 IPv6 round-trip failed: %v, err=%v", redecoded, err)
	}
}
