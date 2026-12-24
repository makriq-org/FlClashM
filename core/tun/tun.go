package tun

import (
	"core/state"
	"fmt"
	"net/netip"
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
	if mtu == 0 {
		mtu = 9000
	}
	_ = dnsHijack
	return InheritedConfig{
		MTU:       mtu,
		Addresses: addresses,
		DNS:       dns,
	}, nil
}
