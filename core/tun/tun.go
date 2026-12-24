package tun

import (
	"core/state"
	"fmt"
	"net"
	"net/netip"
	"strings"
)

type Props struct {
	Fd       int    `json:"fd"`
	Gateway  string `json:"gateway"`
	Gateway6 string `json:"gateway6"`
	Portal   string `json:"portal"`
	Portal6  string `json:"portal6"`
	Dns      string `json:"dns"`
	Dns6     string `json:"dns6"`
}

// InheritedConfig holds the network parameters passed to Concord's tun.start RPC
// alongside an adopted Android VpnService file descriptor handle.
type InheritedConfig struct {
	MTU       uint32
	Addresses []string
	DNS       []string
}

// BuildInheritedConfig constructs the Concord tun.start parameters from
// FlClashM's TUN configuration and Android VPN state.
//
// Concord's inherited TUN API accepts bare IP addresses in `dns` and installs
// `<ip>:53` hijacks for each of them; any concrete IPv4/IPv6 `:53` host entries
// in `dnsHijack` are forwarded alongside the VPN DNS server address. Wildcard
// (`any:53`) or non-53 rules cannot be represented in Concord's current
// `tun.start` schema and are skipped without blocking TUN startup (Android's
// VpnService routes device DNS to the configured VPN DNS IP).
func BuildInheritedConfig(mtu uint32, ipv6Address string, dnsHijack []string) (InheritedConfig, error) {
	if _, err := netip.ParsePrefix(state.DefaultIpv4Address); err != nil {
		return InheritedConfig{}, fmt.Errorf("invalid TUN IPv4 address: %w", err)
	}
	addresses := []string{state.DefaultIpv4Address}
	if ipv6Address != "" {
		if _, err := netip.ParsePrefix(ipv6Address); err != nil {
			return InheritedConfig{}, fmt.Errorf("invalid TUN IPv6 address: %w", err)
		}
		addresses = append(addresses, ipv6Address)
	}
	dns := []string{state.GetDnsServerAddress()}
	seenDNS := map[string]bool{dns[0]: true}
	for _, entry := range dnsHijack {
		if ip := parseDNSHijackIP(entry); ip != "" && !seenDNS[ip] {
			seenDNS[ip] = true
			dns = append(dns, ip)
		}
	}
	if mtu == 0 {
		mtu = 9000
	}
	return InheritedConfig{
		MTU:       mtu,
		Addresses: addresses,
		DNS:       dns,
	}, nil
}

func parseDNSHijackIP(entry string) string {
	trimmed := strings.TrimSpace(entry)
	if trimmed == "" {
		return ""
	}
	for _, prefix := range []string{"udp://", "tcp://"} {
		trimmed = strings.TrimPrefix(trimmed, prefix)
	}
	if addr, err := netip.ParseAddr(trimmed); err == nil {
		return addr.Unmap().String()
	}
	host, port, err := net.SplitHostPort(trimmed)
	if err != nil || port != "53" {
		return ""
	}
	addr, err := netip.ParseAddr(host)
	if err != nil {
		return ""
	}
	return addr.Unmap().String()
}
