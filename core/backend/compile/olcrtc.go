package compile

import (
	"errors"
	"net"
	"net/netip"
	"regexp"
	"strconv"
	"strings"
	"time"
)

var keyPattern = regexp.MustCompile(`^[0-9a-fA-F]{64}$`)

func required(raw Object, key string) (string, error) {
	value := text(raw[key])
	if value == "" || value != strings.TrimSpace(value) {
		return "", errors.New(key + " must be a nonempty trimmed string")
	}
	return value, nil
}

func defaultOlcRTCTransport(provider string) string {
	switch provider {
	case "mtslink", "dion", "vkcalls":
		return "vp8channel"
	default:
		return "datachannel"
	}
}

// buildOlcRTC compiles the public CNC contract and validates provider-specific
// transports and credentials before a Ghostlane process can be launched.
func buildOlcRTC(raw Object, node *Node, serviceUser, servicePassword string) error {
	provider, err := required(raw, "provider")
	if err != nil {
		return err
	}
	room, err := required(raw, "room")
	if err != nil {
		return err
	}
	if provider == "max" {
		if _, err = required(raw, "provider-token"); err != nil {
			return err
		}
	}
	if provider == "vkcalls" && text(raw["provider-token"]) != "" {
		return errors.New("olcrtc vkcalls does not accept provider-token")
	}
	transport := text(raw["transport"])
	if transport == "" {
		transport = defaultOlcRTCTransport(provider)
	}
	switch provider {
	case "salutejazz", "max", "ktalk":
		if transport != "datachannel" {
			return errors.New("selected olcrtc provider requires datachannel")
		}
	case "vkcalls":
		if transport != "vp8channel" && transport != "videochannel" {
			return errors.New("olcrtc vkcalls requires vp8channel or videochannel")
		}
	case "mtslink", "dion":
		if transport != "vp8channel" {
			return errors.New("selected olcrtc provider requires vp8channel")
		}
	}
	key, err := required(raw, "encryption-key")
	if err != nil || !keyPattern.MatchString(key) {
		return errors.New("encryption-key requires 64 hexadecimal characters")
	}
	dns := "system"
	if _, present := raw["dns-server"]; present {
		dns, err = required(raw, "dns-server")
		if err != nil {
			return err
		}
	}
	if strings.EqualFold(dns, "system") {
		dns = "system"
	} else if addr, ok := parseBareIP(dns); ok {
		dns = net.JoinHostPort(addr.String(), "53")
	} else {
		host, port, splitErr := net.SplitHostPort(dns)
		n, _ := strconv.Atoi(port)
		if splitErr != nil || host == "" || n < 1 || n > 65535 || strings.ContainsAny(host, "/@?# ") || controls(host) || strings.IndexByte(host, 92) >= 0 {
			return errors.New("dns-server must be IP, host:port, or system")
		}
	}
	options := copyObject(object(raw["transport-options"]))
	allowed := map[string][]string{
		"vp8channel":   {"fps", "batch-size"},
		"seichannel":   {"fps", "batch-size", "fragment-size", "ack-timeout"},
		"videochannel": {"codec", "width", "height", "fps", "fragment-size", "qr-recovery", "tile-module", "tile-rs"},
	}
	if transport == "datachannel" {
		if _, ok := raw["transport-options"]; ok {
			return errors.New("datachannel does not accept transport-options")
		}
	} else {
		for key := range options {
			if !contains(allowed[transport], key) {
				return errors.New("option is incompatible with the selected olcrtc transport")
			}
		}
	}
	if transport == "videochannel" {
		codec := text(options["codec"])
		if codec == "" {
			codec = "qrcode"
		}
		if codec == "tile" {
			if _, ok := options["fragment-size"]; ok {
				return errors.New("tile codec does not accept QR options")
			}
			if _, ok := options["qr-recovery"]; ok {
				return errors.New("tile codec does not accept QR options")
			}
			for _, dimension := range []string{"width", "height"} {
				if n, ok := number(options[dimension]); ok && n != 1080 {
					return errors.New("tile codec requires 1080 by 1080")
				}
			}
		} else {
			for _, key := range []string{"tile-module", "tile-rs"} {
				if _, ok := options[key]; ok {
					return errors.New("QR codec does not accept tile options")
				}
			}
		}
	}
	if transport == "seichannel" {
		if n, ok := number(options["fragment-size"]); ok && (n < 1 || n > 60000) {
			return errors.New("SEI fragment size is outside supported range")
		}
	}
	auth := Object{"provider": provider}
	if value, ok := raw["provider-token"]; ok {
		auth["token"] = value
	}
	roomObj := Object{"id": room}
	if channel := raw["room-channel"]; channel != nil {
		roomObj["channel"] = channel
	}
	native := Object{
		"mode":   "cnc",
		"auth":   auth,
		"room":   roomObj,
		"crypto": Object{"key": key},
		"net":    Object{"transport": transport, "dns": dns},
		"socks":  Object{"host": "127.0.0.1", "port": node.Port, "user": serviceUser, "pass": servicePassword},
	}
	if dns == "system" {
		object(native["net"])["dns"] = "@flclashm-system-dns@"
		node.Metadata["depends-on-system-dns"] = "true"
	}
	section := map[string]string{"videochannel": "video", "vp8channel": "vp8", "seichannel": "sei"}[transport]
	if section != "" {
		nativeOptions := Object{}
		aliases := map[string]string{"batch-size": "batch_size", "fragment-size": "fragment_size"}
		if section == "video" {
			aliases = map[string]string{"fragment-size": "qr_size", "qr-recovery": "qr_recovery", "tile-module": "tile_module", "tile-rs": "tile_rs"}
		}
		for key, value := range options {
			target := key
			if alias, ok := aliases[key]; ok {
				target = alias
			}
			nativeOptions[target] = value
		}
		if section == "sei" {
			duration, err := Duration(options["ack-timeout"], 2*time.Second, 24*time.Hour, false)
			if err != nil {
				return err
			}
			delete(nativeOptions, "ack-timeout")
			nativeOptions["ack_timeout_ms"] = duration.Milliseconds()
		}
		native[section] = nativeOptions
	}
	return artifact(node, "config.yaml", native)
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
