package compile

import (
	"context"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	_ "embed"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"net/url"
	"strconv"
	"strings"
	"sync"

	"core/backend/netpolicy"
)

//go:embed byebyeedpi-strategies.list
var bundledStrategies string

type ExternalCompiler struct {
	// Trusted host namespace keeps parallel stable/dev/test installations from
	// sharing another application's SOCKS listener during VPN handover.
	PortOffset        int
	Lists             PackageLists
	RemoteLists       RemoteLists
	BuiltinStrategies []string
	// ServiceKey comes from the private backend store in production. A
	// standalone compiler uses a process-local key.
	ServiceKey [32]byte
}

func (e *ExternalCompiler) Compile(ctx context.Context, config, patch Object) ([]Node, error) {
	return e.compile(ctx, config, patch, extractProfileDoH(object(config["dns"])))
}

// ValidateExternalProxy checks whether mapping defines a built-in external
// transport node and validates it through the full node compilation pipeline.
func (e *ExternalCompiler) ValidateExternalProxy(ctx context.Context, mapping map[string]any) (bool, error) {
	kind := strings.ToLower(strings.TrimSpace(text(mapping["type"])))
	if !isExternal(kind) {
		return false, nil
	}
	copied := copyObject(Object(mapping))
	if strings.TrimSpace(text(copied["name"])) == "" {
		copied["name"] = "preview"
	}
	_, err := e.Compile(ctx, Object{"proxies": []any{copied}}, Object{})
	return true, err
}

func (e *ExternalCompiler) compile(ctx context.Context, config, patch Object, profileDoH []string) ([]Node, error) {
	if e.PortOffset < 0 || e.PortOffset > 16384 {
		return nil, errors.New("invalid external listener namespace")
	}
	if strings.EqualFold(strings.TrimSpace(text(object(config["x-flclashm-runtime"])["engine"])), "naiveproxy") {
		return nil, errors.New("legacy top-level naiveproxy runtime selection is unsupported")
	}
	delete(config, "x-flclashm-runtime")
	requests, err := collectRemoteRequests(config)
	if err != nil {
		return nil, err
	}
	local := *e
	if len(local.BuiltinStrategies) == 0 {
		for _, line := range strings.Split(bundledStrategies, "\n") {
			line = strings.TrimSpace(line)
			if line != "" && !strings.HasPrefix(line, "#") {
				local.BuiltinStrategies = append(local.BuiltinStrategies, line)
			}
		}
	}
	if e.RemoteLists != nil {
		resolved, err := e.RemoteLists.Resolve(ctx, requests)
		if err != nil {
			return nil, err
		}
		local.Lists = resolvedLists(resolved)
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	e = &local
	reserved := map[int]bool{}
	for _, source := range []Object{config, patch} {
		for _, key := range []string{"port", "socks-port", "redir-port", "tproxy-port", "mixed-port"} {
			if n, ok := number(source[key]); ok && n > 0 {
				reserved[int(n)] = true
			}
		}
	}
	var controllerAddr string
	if rawController, hasPatchController := patch["external-controller"]; hasPatchController {
		controllerAddr = text(rawController)
	} else {
		controllerAddr = text(config["external-controller"])
	}
	if port, ok := controllerPort(controllerAddr); ok {
		reserved[port] = true
	}
	nodes := []Node{}
	for _, slot := range proxySlots(config) {
		entry := slot.values[slot.index]
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		raw := object(entry)
		kind := strings.ToLower(strings.TrimSpace(text(raw["type"])))
		if !isExternal(kind) {
			continue
		}
		normalized, err := normalizeNode(raw)
		if err != nil {
			return nil, err
		}
		raw = normalized
		if err = ValidateNode(raw, kind); err != nil {
			return nil, err
		}
		name := strings.TrimSpace(text(raw["name"]))
		if name == "" {
			return nil, errors.New("external node name is required")
		}
		start, size := 35000, 512
		switch kind {
		case "byedpi":
			start, size = 35600, 256
		case "olcrtc":
			start, size = 35900, 256
		case "stormdns":
			start, size = 36200, 256
		case "qwdtt":
			start, size = 36500, 256
		case "soar":
			start, size = 36800, 256
		}
		start += e.PortOffset
		seed := 0
		for _, r := range md5Text(name) {
			seed += int(r)
		}
		port := 0
		for offset := 0; offset < size; offset++ {
			candidate := start + (seed+offset)%size
			if !reserved[candidate] {
				port = candidate
				break
			}
		}
		if port == 0 {
			return nil, errors.New("external listener port range exhausted")
		}
		reserved[port] = true
		udp := kind == "byedpi" || kind == "qwdtt"
		if value, explicitUDP := raw["udp"]; explicitUDP {
			udp = value == true
		}
		if kind != "byedpi" && kind != "qwdtt" && udp {
			return nil, errors.New("external transport does not support UDP")
		}
		alwaysOn := raw["always-on"] == true
		node := Node{ID: kind + "-" + md5Text(name), Type: kind, Name: name, Host: "127.0.0.1", Port: port, UDP: udp, AlwaysOn: alwaysOn, Files: map[string]string{}, Metadata: map[string]string{}}
		username, password := e.serviceCredentials(node.ID)
		node.Metadata["service-auth-user"] = username
		node.Metadata["service-auth-password"] = password
		switch kind {
		case "naiveproxy":
			err = buildNaive(raw, &node, username, password)
		case "olcrtc":
			err = buildOlcRTC(raw, &node, username, password)
		case "byedpi":
			err = e.buildByeDPI(ctx, raw, &node, profileDoH)
		case "stormdns":
			err = e.buildStormDNS(ctx, raw, &node, username, password)
		case "qwdtt":
			err = buildQwdtt(raw, &node, username, password)
		case "soar":
			err = e.buildSoar(ctx, raw, &node, username, password)
		}
		if err != nil {
			return nil, fmt.Errorf("%s node %q: %w", kind, name, err)
		}
		nodes = append(nodes, node)
		proxy := Object{
			"name": name, "type": "socks5", "server": node.Host, "port": port,
			"username": username, "password": password, "udp": udp,
		}
		if udp {
			proxy["flclashm-udp-token"] = true
		}
		slot.values[slot.index] = proxy
	}
	return nodes, nil
}

var processServiceKey = sync.OnceValue(func() [32]byte {
	var key [32]byte
	rand.Read(key[:])
	return key
})

func controllerPort(raw string) (int, bool) {
	addr := strings.TrimSpace(raw)
	if addr == "" {
		return 0, false
	}
	idx := strings.LastIndex(addr, ":")
	if idx < 0 || idx+1 >= len(addr) {
		return 0, false
	}
	port, err := strconv.Atoi(strings.TrimSpace(addr[idx+1:]))
	if err != nil || port <= 0 || port > 65535 {
		return 0, false
	}
	return port, true
}

func (e *ExternalCompiler) serviceCredentials(nodeID string) (string, string) {
	key := e.ServiceKey
	if key == ([32]byte{}) {
		key = processServiceKey()
	}
	derive := func(role string) string {
		mac := hmac.New(sha256.New, key[:])
		mac.Write([]byte("flclashm/node-auth/v1/" + role + "/" + nodeID))
		return hex.EncodeToString(mac.Sum(nil))
	}
	return derive("user"), derive("password")
}

func bounded(value any, fallback, minimum, maximum int) (int, error) {
	if value == nil {
		return fallback, nil
	}
	n, ok := number(value)
	if !ok || !matchesType(value, "integer") || n < float64(minimum) || n > float64(maximum) {
		return 0, errors.New("integer outside supported range")
	}
	return int(n), nil
}

func safeURLs(value any) ([]string, error) {
	if value == nil {
		return nil, nil
	}
	values, ok := value.([]any)
	if !ok || len(values) > 16 {
		return nil, errors.New("check URLs must be a list of at most 16 entries")
	}
	result := []string{}
	for _, value := range values {
		address := strings.TrimSpace(text(value))
		if err := netpolicy.ValidateURL(address); err != nil {
			return nil, err
		}
		u, _ := url.Parse(address)
		result = append(result, u.String())
	}
	return result, nil
}

func artifact(node *Node, name string, value any) error {
	raw, err := json.Marshal(value)
	if err != nil {
		return err
	}
	node.Files["built-in-proxies/"+node.Type+"/"+node.ID+"/"+name] = string(raw)
	return nil
}

// parseBootstrapDNS validates and normalizes the shared `dns-server` field
// used by OlcRTC and qWDTT: omitted -> "system", explicit value -> "system",
// bare IP (port 53), or IP:port. Explicit empty or untrimmed strings are rejected.
func parseBootstrapDNS(raw Object) (string, error) {
	if _, present := raw["dns-server"]; !present {
		return "system", nil
	}
	dns, err := required(raw, "dns-server")
	if err != nil {
		return "", err
	}
	if strings.EqualFold(dns, "system") {
		return "system", nil
	}
	if addr, ok := parseBareIP(dns); ok {
		return net.JoinHostPort(addr.String(), "53"), nil
	}
	host, portText, splitErr := net.SplitHostPort(dns)
	port, portErr := strconv.Atoi(portText)
	if splitErr != nil || portErr != nil || host == "" || port < 1 || port > 65535 {
		return "", errors.New("dns-server must be IP, IP:port, or system")
	}
	addr, parseErr := netip.ParseAddr(strings.Trim(host, "[]"))
	if parseErr != nil || addr.Zone() != "" {
		return "", errors.New("dns-server host must be an IP address")
	}
	return net.JoinHostPort(addr.String(), strconv.Itoa(port)), nil
}

// parseBareIP accepts an IPv4/IPv6 literal (including bracketed IPv6) without
// a zone identifier or port, allowing shorthand dns-server values like 1.1.1.1.
func parseBareIP(value string) (netip.Addr, bool) {
	candidate := value
	if strings.HasPrefix(candidate, "[") && strings.HasSuffix(candidate, "]") {
		inner := candidate[1 : len(candidate)-1]
		if !strings.Contains(inner, ":") {
			return netip.Addr{}, false
		}
		candidate = inner
	}
	addr, err := netip.ParseAddr(candidate)
	if err != nil || addr.Zone() != "" {
		return netip.Addr{}, false
	}
	return addr, true
}
