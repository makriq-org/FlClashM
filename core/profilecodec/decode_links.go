package profilecodec

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"strconv"
	"strings"
)

const shareLinkUserAgent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/65.0.3325.162 Safari/537.36"

var validSSCiphers = map[string]bool{
	"aes-128-gcm":                   true,
	"aes-192-gcm":                   true,
	"aes-256-gcm":                   true,
	"chacha20-ietf-poly1305":        true,
	"xchacha20-ietf-poly1305":       true,
	"2022-blake3-aes-128-gcm":       true,
	"2022-blake3-aes-256-gcm":       true,
	"2022-blake3-chacha20-poly1305": true,
	"aes-128-ctr":                   true,
	"aes-192-ctr":                   true,
	"aes-256-ctr":                   true,
	"aes-128-cfb":                   true,
	"aes-192-cfb":                   true,
	"aes-256-cfb":                   true,
	"rc4-md5":                       true,
	"chacha20-ietf":                 true,
	"xchacha20":                     true,
	"none":                          true,
	"plain":                         true,
	"dummy":                         true,
}

func decodeV2RaySubscription(buf []byte) ([]map[string]any, error) {
	data := buf
	if !bytes.Contains(buf, []byte("://")) {
		trimmed := bytes.Trim(buf, " \r\n")
		if decoded, ok := decodeBase64Any(string(trimmed)); ok {
			data = decoded
		}
	}

	proxies := make([]map[string]any, 0)
	names := make(map[string]int)
	for _, rawLine := range bytes.Split(data, []byte("\n")) {
		line := strings.TrimRight(string(rawLine), " \r")
		if line == "" {
			continue
		}
		scheme, body, ok := strings.Cut(line, "://")
		if !ok {
			continue
		}
		scheme = strings.ToLower(scheme)
		switch scheme {
		case "ss":
			decodeSS(scheme, line, names, &proxies)
		case "ssr":
			decodeSSR(scheme, body, names, &proxies)
		case "vmess":
			decodeVmess(scheme, body, line, names, &proxies)
		case "vless":
			decodeVless(scheme, line, names, &proxies)
		case "trojan":
			decodeTrojan(scheme, line, names, &proxies)
		case "hysteria":
			decodeHysteria(scheme, line, names, &proxies)
		case "hysteria2", "hy2", "hysteria2+realm", "hy2+realm":
			decodeHysteria2(scheme, line, names, &proxies)
		case "tuic":
			decodeTuic(scheme, line, names, &proxies)
		case "socks", "socks5", "socks5h", "http", "https":
			decodeSocksHTTP(scheme, line, names, &proxies)
		case "anytls":
			decodeAnyTLS(line, names, &proxies)
		case "naive+https", "naive+quic":
			decodeNaive(scheme, line, names, &proxies)
		case "mierus":
			decodeMieru(line, names, &proxies)
		}
	}
	if len(proxies) == 0 {
		return nil, errors.New("convert v2ray subscribe error: format invalid")
	}
	return proxies, nil
}

func decodeBase64Any(s string) ([]byte, bool) {
	s = strings.TrimSpace(s)
	if s == "" {
		return nil, false
	}
	for _, enc := range []*base64.Encoding{
		base64.RawStdEncoding,
		base64.StdEncoding,
		base64.RawURLEncoding,
		base64.URLEncoding,
	} {
		if b, err := enc.DecodeString(s); err == nil {
			return b, true
		}
	}
	return nil, false
}

func decodeBase64Std(s string) ([]byte, bool) {
	s = strings.TrimSpace(s)
	if b, err := base64.StdEncoding.DecodeString(s); err == nil {
		return b, true
	}
	if b, err := base64.RawStdEncoding.DecodeString(strings.TrimRight(s, "=")); err == nil {
		return b, true
	}
	return nil, false
}

func decodeBase64URL(s string) ([]byte, bool) {
	s = strings.TrimSpace(s)
	if b, err := base64.URLEncoding.DecodeString(s); err == nil {
		return b, true
	}
	if b, err := base64.RawURLEncoding.DecodeString(strings.TrimRight(s, "=")); err == nil {
		return b, true
	}
	return nil, false
}

func uniqueProxyName(names map[string]int, name string) string {
	if count, exists := names[name]; exists {
		for {
			count++
			candidate := fmt.Sprintf("%s-%02d", name, count)
			if _, taken := names[candidate]; !taken {
				names[name] = count
				names[candidate] = 0
				return candidate
			}
		}
	}
	names[name] = 0
	return name
}

func parseGoBool(s string) (bool, bool) {
	v, err := strconv.ParseBool(s)
	return v, err == nil
}

func truthy(s string) bool {
	v, ok := parseGoBool(s)
	return ok && v
}

func setNonEmpty(m map[string]any, key, value string) {
	if value != "" {
		m[key] = value
	}
}

func setALPN(m map[string]any, value string) {
	if value != "" {
		m["alpn"] = strings.Split(value, ",")
	}
}

func decodeSS(scheme, line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil {
		return
	}
	fragment := u.Fragment
	if u.Port() == "" {
		decoded, ok := decodeBase64Any(strings.TrimRight(u.Host, "="))
		if !ok {
			return
		}
		reparsed, err := url.Parse("ss://" + string(decoded))
		if err != nil {
			return
		}
		u = reparsed
	}
	if u.Hostname() == "" || u.Port() == "" {
		return
	}
	var cipher, password string
	if u.User != nil {
		cipher = u.User.Username()
		if pass, hasPass := u.User.Password(); hasPass {
			password = pass
		} else {
			raw, ok := decodeBase64URL(cipher)
			if !ok {
				raw, _ = decodeBase64Std(cipher)
			}
			c, p, found := strings.Cut(string(raw), ":")
			if !found {
				return
			}
			cipher, password = c, p
			if !validSSCiphers[strings.ToLower(cipher)] {
				if alt, ok := decodeBase64Std(u.User.Username()); ok {
					if c2, p2, found2 := strings.Cut(string(alt), ":"); found2 {
						cipher, password = c2, p2
					}
				}
			}
		}
	}
	if cipher == "" {
		return
	}
	name := uniqueProxyName(names, fragment)
	m := map[string]any{
		"name":     name,
		"type":     scheme,
		"server":   u.Hostname(),
		"port":     u.Port(),
		"cipher":   cipher,
		"password": password,
		"udp":      true,
	}
	q := u.Query()
	if q.Get("udp-over-tcp") == "true" || q.Get("uot") == "1" {
		m["udp-over-tcp"] = true
	}
	plugin := q.Get("plugin")
	if strings.Contains(plugin, ";") {
		pluginQuery, _ := url.ParseQuery("pluginName=" + strings.ReplaceAll(plugin, ";", "&"))
		pluginName := pluginQuery.Get("pluginName")
		if strings.Contains(pluginName, "obfs") {
			m["plugin"] = "obfs"
			m["plugin-opts"] = map[string]any{
				"mode": pluginQuery.Get("obfs"),
				"host": pluginQuery.Get("obfs-host"),
			}
		} else if strings.Contains(pluginName, "v2ray-plugin") {
			mode := pluginQuery.Get("mode")
			if mode == "" {
				mode = pluginQuery.Get("obfs")
			}
			host := pluginQuery.Get("host")
			if host == "" {
				host = pluginQuery.Get("obfs-host")
			}
			m["plugin"] = "v2ray-plugin"
			m["plugin-opts"] = map[string]any{
				"mode": mode,
				"host": host,
				"path": pluginQuery.Get("path"),
				"tls":  strings.Contains(plugin, "tls"),
			}
		}
	}
	*out = append(*out, m)
}

func decodeSSR(scheme, body string, names map[string]int, out *[]map[string]any) {
	decoded, ok := decodeBase64Any(body)
	if !ok {
		return
	}
	before, after, found := strings.Cut(string(decoded), "/?")
	if !found {
		return
	}
	parts := strings.Split(before, ":")
	if len(parts) < 6 {
		return
	}
	// Parse the last 5 fields from the right so IPv6 addresses containing ':'
	// remain intact as the server field.
	n := len(parts)
	server := strings.TrimPrefix(strings.TrimSuffix(strings.Join(parts[:n-5], ":"), "]"), "[")
	port, protocol, cipher, obfs, passEnc := parts[n-5], parts[n-4], parts[n-3], parts[n-2], parts[n-1]
	if server == "" || port == "" {
		return
	}
	urlSafe := func(s string) string {
		s = strings.ReplaceAll(s, "+", "-")
		s = strings.ReplaceAll(s, "/", "_")
		return s
	}
	decodeURLSafe := func(s string) string {
		if b, ok := decodeBase64URL(urlSafe(s)); ok {
			return string(b)
		}
		return ""
	}
	query, err := url.ParseQuery(urlSafe(after))
	if err != nil {
		return
	}
	m := map[string]any{
		"name":     uniqueProxyName(names, decodeURLSafe(query.Get("remarks"))),
		"type":     scheme,
		"server":   server,
		"port":     port,
		"protocol": protocol,
		"cipher":   cipher,
		"obfs":     obfs,
		"password": decodeURLSafe(passEnc),
		"udp":      true,
	}
	setNonEmpty(m, "obfs-param", decodeURLSafe(query.Get("obfsparam")))
	setNonEmpty(m, "protocol-param", decodeURLSafe(query.Get("protoparam")))
	*out = append(*out, m)
}

func buildHTTPOpts(path, host, method string) map[string]any {
	headers := map[string]any{}
	if host != "" {
		headers["Host"] = []string{host}
	}
	if path == "" {
		path = "/"
	}
	opts := map[string]any{
		"path":    []string{path},
		"headers": headers,
	}
	setNonEmpty(opts, "method", method)
	return opts
}

func buildH2Opts(path, host string) map[string]any {
	if path == "" {
		path = "/"
	}
	opts := map[string]any{"path": path}
	if host != "" {
		opts["host"] = []string{host}
	}
	return opts
}

func applyHTTPUpgrade(proxy, opts map[string]any, network string) {
	if network == "httpupgrade" {
		proxy["network"] = "ws"
		opts["v2ray-http-upgrade"] = true
	}
}

func applyWSEarlyData(opts map[string]any, network string, early int64) {
	if network == "ws" {
		opts["max-early-data"] = early
		opts["early-data-header-name"] = "Sec-WebSocket-Protocol"
	} else {
		opts["v2ray-http-upgrade-fast-open"] = true
	}
}

func clientFingerprint(q url.Values) string {
	if fp := q.Get("fp"); fp != "" {
		return fp
	}
	return "chrome"
}

func decodeVShareLink(names map[string]int, u *url.URL, scheme string) (map[string]any, error) {
	if u.Hostname() == "" {
		return nil, errors.New("hostname is empty")
	}
	if u.Port() == "" {
		return nil, errors.New("port is empty")
	}
	q := u.Query()
	uuid := ""
	if u.User != nil {
		uuid = u.User.Username()
	}
	proxy := map[string]any{
		"name":   uniqueProxyName(names, u.Fragment),
		"type":   scheme,
		"server": u.Hostname(),
		"port":   u.Port(),
		"uuid":   uuid,
		"udp":    true,
	}
	security := strings.ToLower(q.Get("security"))
	if strings.HasSuffix(security, "tls") || security == "reality" {
		proxy["tls"] = true
		proxy["client-fingerprint"] = clientFingerprint(q)
		setALPN(proxy, q.Get("alpn"))
		setNonEmpty(proxy, "fingerprint", q.Get("pcs"))
	}
	setNonEmpty(proxy, "servername", q.Get("sni"))
	if pbk := q.Get("pbk"); pbk != "" {
		reality := map[string]any{
			"public-key": pbk,
			"short-id":   q.Get("sid"),
		}
		if enabled, ok := parseGoBool(q.Get("support-x25519mlkem768")); ok {
			reality["support-x25519mlkem768"] = enabled
		}
		proxy["reality-opts"] = reality
	}
	switch q.Get("packetEncoding") {
	case "none":
	case "packet":
		proxy["packet-addr"] = true
	default:
		proxy["xudp"] = true
	}
	network := strings.ToLower(q.Get("type"))
	if network == "" {
		network = "tcp"
	}
	if network == "tcp" && strings.ToLower(q.Get("headerType")) == "http" {
		network = "http"
	} else if network == "http" {
		network = "h2"
	}
	proxy["network"] = network
	switch network {
	case "http":
		proxy["http-opts"] = buildHTTPOpts(q.Get("path"), q.Get("host"), q.Get("method"))
	case "h2":
		proxy["h2-opts"] = buildH2Opts(q.Get("path"), q.Get("host"))
	case "ws", "httpupgrade":
		opts := map[string]any{
			"path": q.Get("path"),
			"headers": map[string]any{
				"User-Agent": shareLinkUserAgent,
				"Host":       q.Get("host"),
			},
		}
		applyHTTPUpgrade(proxy, opts, network)
		if ed := q.Get("ed"); ed != "" {
			early, err := strconv.ParseInt(ed, 10, 64)
			if err != nil {
				return nil, err
			}
			applyWSEarlyData(opts, network, early)
		}
		setNonEmpty(opts, "early-data-header-name", q.Get("eh"))
		proxy["ws-opts"] = opts
	case "grpc":
		proxy["grpc-opts"] = map[string]any{"grpc-service-name": q.Get("serviceName")}
	case "xhttp":
		opts := map[string]any{}
		for _, key := range []string{"path", "host", "mode"} {
			setNonEmpty(opts, key, q.Get(key))
		}
		if extra := strings.TrimSpace(q.Get("extra")); extra != "" {
			parseXHTTPExtra(opts, extra)
		}
		proxy["xhttp-opts"] = opts
	}
	return proxy, nil
}

func parseXHTTPExtra(opts map[string]any, raw string) {
	var parsed map[string]any
	if err := json.Unmarshal([]byte(raw), &parsed); err != nil || len(parsed) == 0 {
		return
	}
	if headers, ok := parsed["headers"].(map[string]any); ok && len(headers) > 0 {
		cleanHeaders := make(map[string]any, len(headers))
		for k, v := range headers {
			if k != "" && v != nil {
				cleanHeaders[k] = fmt.Sprint(v)
			}
		}
		if len(cleanHeaders) > 0 {
			opts["headers"] = cleanHeaders
		}
	}
	keyMap := map[string]string{
		"noGRPCHeader":             "no-grpc-header",
		"xPaddingBytes":            "x-padding-bytes",
		"scMaxEachPostBytes":       "sc-max-each-post-bytes",
		"scMinPostsIntervalMs":     "sc-min-posts-interval-ms",
		"scMaxBufferedPosts":       "sc-max-buffered-posts",
		"scStreamUpServerSecs":     "sc-stream-up-server-secs",
		"xmux":                     "xmux",
		"downloadSettings":         "download-settings",
		"no-grpc-header":           "no-grpc-header",
		"x-padding-bytes":          "x-padding-bytes",
		"sc-max-each-post-bytes":   "sc-max-each-post-bytes",
		"sc-min-posts-interval-ms": "sc-min-posts-interval-ms",
		"sc-max-buffered-posts":    "sc-max-buffered-posts",
		"sc-stream-up-server-secs": "sc-stream-up-server-secs",
		"download-settings":        "download-settings",
	}
	for src, dst := range keyMap {
		if val, ok := parsed[src]; ok && val != nil {
			opts[dst] = val
		}
	}
}

func decodeVless(scheme, line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil {
		return
	}
	if decoded, ok := decodeBase64Any(u.Hostname()); ok && u.Port() == "" {
		if reparsed, err := url.Parse(scheme + "://" + string(decoded)); err == nil && reparsed.Host != "" {
			u.Host = reparsed.Host
		}
	}
	proxy, err := decodeVShareLink(names, u, scheme)
	if err != nil {
		return
	}
	q := u.Query()
	setNonEmpty(proxy, "flow", strings.ToLower(q.Get("flow")))
	setNonEmpty(proxy, "encryption", q.Get("encryption"))
	*out = append(*out, proxy)
}

func decodeVmess(scheme, body, line string, names map[string]int, out *[]map[string]any) {
	decoded, ok := decodeBase64Any(body)
	if !ok {
		u, err := url.Parse(line)
		if err != nil {
			return
		}
		proxy, err := decodeVShareLink(names, u, scheme)
		if err != nil {
			return
		}
		proxy["alterId"] = 0
		cipher := u.Query().Get("encryption")
		if cipher == "" {
			cipher = "auto"
		}
		proxy["cipher"] = cipher
		*out = append(*out, proxy)
		return
	}
	var values map[string]any
	if err := json.Unmarshal(decoded, &values); err != nil {
		return
	}
	ps, ok := values["ps"].(string)
	if !ok {
		return
	}
	strOf := func(k string) string {
		s, _ := values[k].(string)
		return s
	}
	aid := values["aid"]
	if aid == nil {
		aid = 0
	}
	cipher := strOf("scy")
	if cipher == "" {
		cipher = "auto"
	}
	vmess := map[string]any{
		"name":             uniqueProxyName(names, ps),
		"type":             scheme,
		"server":           values["add"],
		"port":             values["port"],
		"uuid":             values["id"],
		"alterId":          aid,
		"cipher":           cipher,
		"udp":              true,
		"xudp":             true,
		"tls":              false,
		"skip-cert-verify": false,
	}
	setNonEmpty(vmess, "servername", strOf("sni"))
	network := ""
	if netStr, ok := values["net"].(string); ok {
		network = strings.ToLower(netStr)
		if strOf("type") == "http" {
			network = "http"
		} else if network == "http" {
			network = "h2"
		}
		vmess["network"] = network
	}
	if tlsStr, ok := values["tls"].(string); ok {
		if strings.HasSuffix(strings.ToLower(tlsStr), "tls") {
			vmess["tls"] = true
		}
		if alpn, ok := values["alpn"].(string); ok && alpn != "" {
			vmess["alpn"] = strings.Split(alpn, ",")
		}
		setNonEmpty(vmess, "client-fingerprint", strOf("fp"))
	}
	host := strOf("host")
	path := strOf("path")
	switch network {
	case "http":
		vmess["http-opts"] = buildHTTPOpts(path, host, "")
	case "h2":
		vmess["h2-opts"] = buildH2Opts(path, host)
	case "ws", "httpupgrade":
		headers := map[string]any{}
		setNonEmpty(headers, "Host", host)
		opts := map[string]any{"path": "/", "headers": headers}
		applyHTTPUpgrade(vmess, opts, network)
		if path != "" {
			finalPath := path
			if pu, err := url.Parse(path); err == nil {
				pq := pu.Query()
				if ed := pq.Get("ed"); ed != "" {
					if size, err := strconv.ParseInt(ed, 10, 64); err == nil {
						applyWSEarlyData(opts, network, size)
						pq.Del("ed")
						pu.RawQuery = pq.Encode()
						finalPath = pu.String()
					}
				}
				setNonEmpty(opts, "early-data-header-name", pq.Get("eh"))
			}
			opts["path"] = finalPath
		}
		vmess["ws-opts"] = opts
	case "grpc":
		vmess["grpc-opts"] = map[string]any{"grpc-service-name": values["path"]}
	}
	*out = append(*out, vmess)
}

func decodeTrojan(scheme, line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil || u.Hostname() == "" || u.Port() == "" {
		return
	}
	q := u.Query()
	password := ""
	if u.User != nil {
		password = u.User.Username()
	}
	m := map[string]any{
		"name":               uniqueProxyName(names, u.Fragment),
		"type":               scheme,
		"server":             u.Hostname(),
		"port":               u.Port(),
		"password":           password,
		"udp":                true,
		"skip-cert-verify":   truthy(q.Get("allowInsecure")),
		"client-fingerprint": clientFingerprint(q),
	}
	setNonEmpty(m, "sni", q.Get("sni"))
	setALPN(m, q.Get("alpn"))
	network := strings.ToLower(q.Get("type"))
	setNonEmpty(m, "network", network)
	switch network {
	case "ws", "httpupgrade":
		opts := map[string]any{
			"path":    q.Get("path"),
			"headers": map[string]any{"User-Agent": shareLinkUserAgent},
		}
		applyHTTPUpgrade(m, opts, network)
		m["ws-opts"] = opts
	case "grpc":
		m["grpc-opts"] = map[string]any{"grpc-service-name": q.Get("serviceName")}
	}
	setNonEmpty(m, "fingerprint", q.Get("pcs"))
	*out = append(*out, m)
}

func decodeHysteria(scheme, line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil || u.Hostname() == "" || u.Port() == "" {
		return
	}
	q := u.Query()
	up := q.Get("up")
	if up == "" {
		up = q.Get("upmbps")
	}
	down := q.Get("down")
	if down == "" {
		down = q.Get("downmbps")
	}
	m := map[string]any{
		"name":             uniqueProxyName(names, u.Fragment),
		"type":             scheme,
		"server":           u.Hostname(),
		"port":             u.Port(),
		"sni":              q.Get("peer"),
		"obfs":             q.Get("obfs"),
		"auth_str":         q.Get("auth"),
		"protocol":         q.Get("protocol"),
		"down":             down,
		"up":               up,
		"skip-cert-verify": truthy(q.Get("insecure")),
	}
	setALPN(m, q.Get("alpn"))
	*out = append(*out, m)
}

func splitHysteria2Ports(line string) (string, string) {
	at := strings.Index(line, "://")
	if at < 0 {
		return line, ""
	}
	head, rest := line[:at+3], line[at+3:]
	tailIdx := strings.IndexAny(rest, "/?#")
	auth, tail := rest, ""
	if tailIdx >= 0 {
		auth, tail = rest[:tailIdx], rest[tailIdx:]
	}
	userinfo := ""
	if atUser := strings.LastIndexByte(auth, '@'); atUser >= 0 {
		userinfo, auth = auth[:atUser+1], auth[atUser+1:]
	}
	var host, ports string
	if strings.HasPrefix(auth, "[") {
		closeBracket := strings.IndexByte(auth, ']')
		if closeBracket < 0 || closeBracket+1 >= len(auth) || auth[closeBracket+1] != ':' {
			return line, ""
		}
		host, ports = auth[:closeBracket+1], auth[closeBracket+2:]
	} else {
		colon := strings.LastIndexByte(auth, ':')
		if colon < 0 {
			return line, ""
		}
		host, ports = auth[:colon], auth[colon+1:]
	}
	if !strings.ContainsAny(ports, ",-") {
		return line, ""
	}
	firstEnd := strings.IndexAny(ports, ",-")
	first := ports[:firstEnd]
	if first == "" {
		return line, ""
	}
	return head + userinfo + host + ":" + first + tail, ports
}

func decodeHysteria2(scheme, line string, names map[string]int, out *[]map[string]any) {
	realm := strings.HasSuffix(scheme, "+realm")
	hopLine, ports := splitHysteria2Ports(line)
	u, err := url.Parse(hopLine)
	if err != nil || u.Hostname() == "" {
		return
	}
	q := u.Query()
	port := u.Port()
	if port == "" {
		port = "443"
	}
	m := map[string]any{
		"name":             uniqueProxyName(names, u.Fragment),
		"type":             "hysteria2",
		"server":           u.Hostname(),
		"port":             port,
		"obfs":             q.Get("obfs"),
		"obfs-password":    q.Get("obfs-password"),
		"sni":              q.Get("sni"),
		"skip-cert-verify": truthy(q.Get("insecure")),
		"fingerprint":      q.Get("pinSHA256"),
		"down":             q.Get("down"),
		"up":               q.Get("up"),
	}
	setNonEmpty(m, "ports", ports)
	setALPN(m, q.Get("alpn"))
	if realm {
		token := ""
		if u.User != nil {
			token = u.User.String()
			if unescaped, err := url.PathUnescape(token); err == nil {
				token = unescaped
			}
		}
		host := u.Host
		opts := map[string]any{
			"enable":     true,
			"server-url": "https://" + host,
		}
		setNonEmpty(opts, "token", token)
		setNonEmpty(opts, "realm-id", strings.TrimPrefix(u.Path, "/"))
		if stuns := q["stun"]; len(stuns) > 0 {
			opts["stun-servers"] = stuns
		}
		m["realm-opts"] = opts
		setNonEmpty(m, "password", q.Get("auth"))
	} else if u.User != nil {
		pass := u.User.Username()
		if p, ok := u.User.Password(); ok {
			pass += ":" + p
		}
		setNonEmpty(m, "password", pass)
	}
	*out = append(*out, m)
}

func decodeTuic(scheme, line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil || u.Hostname() == "" || u.Port() == "" {
		return
	}
	q := u.Query()
	m := map[string]any{
		"name":   uniqueProxyName(names, u.Fragment),
		"type":   scheme,
		"server": u.Hostname(),
		"port":   u.Port(),
		"udp":    true,
	}
	if u.User != nil {
		if pass, ok := u.User.Password(); ok {
			m["uuid"] = u.User.Username()
			m["password"] = pass
		} else {
			m["token"] = u.User.Username()
		}
	}
	setNonEmpty(m, "congestion-controller", q.Get("congestion_control"))
	setALPN(m, q.Get("alpn"))
	setNonEmpty(m, "sni", q.Get("sni"))
	if q.Get("disable_sni") == "1" {
		m["disable-sni"] = true
	}
	setNonEmpty(m, "udp-relay-mode", q.Get("udp_relay_mode"))
	*out = append(*out, m)
}

func decodeSocksHTTP(scheme, line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil || u.Hostname() == "" || u.Port() == "" {
		return
	}
	remarks := u.Fragment
	if remarks == "" {
		remarks = u.Hostname() + ":" + u.Port()
	}
	var username, password string
	if u.User != nil {
		raw := u.User.Username()
		if p, ok := u.User.Password(); ok {
			raw += ":" + p
		} else if decoded, ok := decodeBase64Std(raw); ok {
			raw = string(decoded)
		}
		userPart, passPart, hasColon := strings.Cut(raw, ":")
		username = userPart
		if hasColon {
			password = passPart
		}
	}
	kind := "socks5"
	if scheme == "http" || scheme == "https" {
		kind = "http"
	}
	m := map[string]any{
		"name":             uniqueProxyName(names, remarks),
		"type":             kind,
		"server":           u.Hostname(),
		"port":             u.Port(),
		"username":         username,
		"password":         password,
		"skip-cert-verify": true,
	}
	if scheme == "https" {
		m["tls"] = true
	}
	*out = append(*out, m)
}

func decodeAnyTLS(line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil || u.Hostname() == "" || u.Port() == "" {
		return
	}
	remarks := u.Fragment
	if remarks == "" {
		remarks = u.Hostname() + ":" + u.Port()
	}
	var username, password string
	if u.User != nil {
		username = u.User.Username()
		if p, ok := u.User.Password(); ok {
			password = p
		} else {
			password = username
		}
	}
	q := u.Query()
	*out = append(*out, map[string]any{
		"name":             uniqueProxyName(names, remarks),
		"type":             "anytls",
		"server":           u.Hostname(),
		"port":             u.Port(),
		"username":         username,
		"password":         password,
		"sni":              q.Get("sni"),
		"fingerprint":      q.Get("hpkp"),
		"skip-cert-verify": q.Get("insecure") == "1",
		"udp":              true,
	})
}

func decodeNaive(scheme, line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil || u.Hostname() == "" {
		return
	}
	port := u.Port()
	if port == "" {
		port = "443"
	}
	remarks := u.Fragment
	if remarks == "" {
		remarks = u.Hostname() + ":" + port
	}
	var username, password string
	if u.User != nil {
		username = u.User.Username()
		password, _ = u.User.Password()
	}
	q := u.Query()
	m := map[string]any{
		"name":     uniqueProxyName(names, remarks),
		"type":     "naive",
		"server":   u.Hostname(),
		"port":     port,
		"username": username,
		"password": password,
		"quic":     scheme == "naive+quic",
	}
	if rawHeaders := q.Get("extra-headers"); rawHeaders != "" {
		headers := map[string]any{}
		for _, hdrLine := range strings.Split(rawHeaders, "\r\n") {
			if k, v, ok := strings.Cut(hdrLine, ":"); ok {
				if k = strings.TrimSpace(k); k != "" {
					headers[k] = strings.TrimSpace(v)
				}
			}
		}
		if len(headers) > 0 {
			m["headers"] = headers
		}
	}
	setNonEmpty(m, "sni", q.Get("sni"))
	if c, err := strconv.ParseUint(q.Get("insecure-concurrency"), 10, 32); err == nil {
		m["insecure-concurrency"] = c
	}
	*out = append(*out, m)
}

func decodeMieru(line string, names map[string]int, out *[]map[string]any) {
	u, err := url.Parse(line)
	if err != nil || u.Hostname() == "" {
		return
	}
	q := u.Query()
	base := u.Fragment
	if base == "" {
		base = q.Get("profile")
	}
	if base == "" {
		base = u.Hostname()
	}
	ports := q["port"]
	protocols := q["protocol"]
	if len(ports) == 0 || len(ports) != len(protocols) {
		return
	}
	var username, password string
	if u.User != nil {
		username = u.User.Username()
		password, _ = u.User.Password()
	}
	for i, port := range ports {
		protocol := protocols[i]
		m := map[string]any{
			"name":      uniqueProxyName(names, fmt.Sprintf("%s:%s/%s", base, port, protocol)),
			"type":      "mieru",
			"server":    u.Hostname(),
			"transport": protocol,
			"udp":       true,
			"username":  username,
			"password":  password,
		}
		if strings.ContainsRune(port, '-') {
			m["port-range"] = port
		} else {
			n, err := strconv.ParseInt(port, 10, 64)
			if err != nil {
				continue
			}
			m["port"] = n
		}
		for _, key := range []string{"multiplexing", "handshake-mode", "traffic-pattern"} {
			setNonEmpty(m, key, q.Get(key))
		}
		*out = append(*out, m)
	}
}
