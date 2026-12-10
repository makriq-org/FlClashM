package compile

import (
	"errors"
	"net"
	"net/netip"
	"strconv"
	"strings"
)

// buildQwdtt компилирует публичный контракт qWDTT в приватный JSON.
//
// Секреты (пароль подключения и пароль локального SOCKS5) попадают только в
// файл, который host пишет с правами 0600; в argv процесса их нет.
func buildQwdtt(raw Object, node *Node, serviceUser, servicePassword string) error {
	server := strings.TrimSpace(text(raw["server"]))
	if server == "" || serverPattern.MatchString(server) || strings.Contains(server, ";") || controls(server) {
		return errors.New("server must be a host name or IP")
	}
	if strings.ContainsAny(server, "[]:") {
		address, err := netip.ParseAddr(strings.TrimSuffix(strings.TrimPrefix(server, "["), "]"))
		if err != nil || address.Zone() != "" {
			return errors.New("invalid server address")
		}
		server = address.String()
	}
	port, err := bounded(raw["port"], 0, 1, 65535)
	if err != nil {
		return err
	}
	password := text(raw["password"])
	if strings.TrimSpace(password) == "" || controls(password) || strings.Contains(password, "|") || password != strings.TrimSpace(password) {
		return errors.New("password must be a nonempty single-line string without | or edge spaces")
	}

	workers, err := qwdttWorkers(raw["workers"])
	if err != nil {
		return err
	}

	tunnel := strings.ToLower(strings.TrimSpace(text(raw["tunnel"])))
	if tunnel == "" {
		tunnel = "wireguard"
	}
	if !contains([]string{"wireguard", "wireguard-direct", "raw-ip"}, tunnel) {
		return errors.New("tunnel must be wireguard, wireguard-direct or raw-ip")
	}
	obfs := strings.ToLower(strings.TrimSpace(text(raw["obfs"])))
	if obfs == "" {
		obfs = "audio"
	}
	if !contains([]string{"audio", "video", "unified"}, obfs) {
		return errors.New("obfs must be audio, video or unified")
	}
	udp := true
	if value, ok := raw["udp"]; ok {
		udp = value == true
	}
	transport := strings.ToLower(strings.TrimSpace(text(raw["turn-transport"])))
	if transport == "" {
		transport = "udp"
	}
	if transport != "udp" && transport != "tcp" {
		return errors.New("turn-transport must be udp or tcp")
	}

	turnServers := []string{}
	if value, ok := raw["turn-servers"]; ok {
		entries, ok := value.([]any)
		if !ok || len(entries) > 64 {
			return errors.New("turn-servers must be a list of at most 64 addresses")
		}
		for _, entry := range entries {
			address := strings.TrimSpace(text(entry))
			host, turnEntryPort, err := qwdttTurnAddress(address)
			if err != nil {
				return err
			}
			if turnEntryPort != "" {
				turnServers = append(turnServers, net.JoinHostPort(host, turnEntryPort))
			} else if strings.Contains(host, ":") {
				turnServers = append(turnServers, "["+host+"]")
			} else {
				turnServers = append(turnServers, host)
			}
		}
	}
	turnPort, err := bounded(raw["turn-port"], 0, 1, 65535)
	if err != nil {
		return err
	}

	dns := strings.TrimSpace(text(raw["dns-server"]))
	if dns == "" || strings.EqualFold(dns, "system") {
		dns = "system"
	}
	if dns != "system" {
		if addr, ok := parseBareIP(dns); ok {
			dns = net.JoinHostPort(addr.String(), "53")
		} else {
			host, portText, err := net.SplitHostPort(dns)
			number, _ := strconv.Atoi(portText)
			if err != nil || host == "" || number < 1 || number > 65535 || strings.ContainsAny(host, "/@?# ") || controls(host) || strings.IndexByte(host, 92) >= 0 {
				return errors.New("dns-server must be IP, IP:port, or system")
			}
			address, parseErr := netip.ParseAddr(strings.Trim(host, "[]"))
			if parseErr != nil || address.Zone() != "" {
				return errors.New("dns-server host must be an IP address")
			}
			dns = net.JoinHostPort(address.String(), strconv.Itoa(number))
		}
	}

	native := Object{
		"mode":     "socks",
		"peer":     net.JoinHostPort(server, strconv.Itoa(port)),
		"password": password,
		// qWDTT сам регистрирует гостя VK Teams и создаёт звонок, поэтому
		// ссылки на звонки и вход в аккаунт VK не нужны.
		"vk-auth":        "teams",
		"workers":        workers,
		"tunnel":         tunnel,
		"obfs":           obfs,
		"udp":            udp,
		"turn-transport": transport,
		// DNS внутри туннеля всегда выдаёт сервер: профиль им не управляет.
		"dns-server": "system",
		"socks": Object{
			"listen":    net.JoinHostPort(node.Host, strconv.Itoa(node.Port)),
			"username":  serviceUser,
			"password":  servicePassword,
			"auth":      true,
			"udp":       udp,
			"udp-token": udp,
		},
		"device-id":    node.ID,
		"captcha-mode": "native",
	}
	if len(turnServers) > 0 {
		native["turn-servers"] = turnServers
	}
	if turnPort > 0 {
		native["turn-port"] = turnPort
	}
	// dns-server задаёт резолвер самого qWDTT: им он находит VK и адрес сервера
	// до подъёма туннеля. Публичные резолверы на мобильных сетях часто
	// заблокированы, поэтому system означает DNS физической сети; адреса
	// подставляет host при запуске узла.
	if dns == "system" {
		native["go-dns"] = "operator"
		node.Metadata["depends-on-system-dns"] = "true"
	} else {
		native["go-dns"] = "custom:" + dns
	}
	return artifact(node, "config.json", native)
}

// qwdttWorkers проверяет число потоков узла. qWDTT работает только через VK
// Teams, где каждые 9 потоков — отдельный гость VK и отдельный звонок, поэтому
// допустимы кратные 9 значения от 9 до 54 (go_client: teamsWorkerPlan).
func qwdttWorkers(value any) (int, error) {
	workers, err := bounded(value, qwdttWorkersPerCall, 1, maxQwdttWorkers)
	if err != nil {
		return 0, err
	}
	if workers < qwdttWorkersPerCall || workers%qwdttWorkersPerCall != 0 {
		return 0, errors.New("workers must be a multiple of 9 from 9 to 54 in VK Teams mode")
	}
	return workers, nil
}

const (
	// qwdttWorkersPerCall — потоков на одного гостя VK Teams (один звонок).
	qwdttWorkersPerCall = 9
	// maxQwdttWorkers — потолок: 6 гостей (SettingsStore.TEAMS_MAX_WORKERS).
	maxQwdttWorkers = 54
)

// qwdttTurnAddress проверяет адрес TURN-сервера и возвращает host и port
// (пустой порт означает «взять из turn-port или из ответа VK»).
func qwdttTurnAddress(value string) (string, string, error) {
	if value == "" || serverPattern.MatchString(value) || strings.Contains(value, ";") || controls(value) {
		return "", "", errors.New("turn-servers entries must be host or host:port")
	}
	host, port, err := net.SplitHostPort(value)
	if err != nil {
		host, port = value, ""
		if strings.HasPrefix(value, "[") && strings.HasSuffix(value, "]") {
			host = value[1 : len(value)-1]
		}
	}
	host = strings.TrimSpace(host)
	if host == "" || strings.ContainsAny(host, "[]/") {
		return "", "", errors.New("turn-servers entries must be host or host:port")
	}
	if strings.Contains(host, ":") {
		if address, err := netip.ParseAddr(host); err != nil || address.Zone() != "" {
			return "", "", errors.New("invalid turn server address")
		}
	}
	if port != "" {
		n, err := strconv.Atoi(port)
		if err != nil || n < 1 || n > 65535 {
			return "", "", errors.New("turn server port must be within 1..65535")
		}
	}
	return host, port, nil
}
