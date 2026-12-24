package tun

import (
	"core/state"
	"slices"
	"testing"
)

func TestBuildInheritedConfigForwardsConcreteDNSHijackIPs(t *testing.T) {
	cfg, err := BuildInheritedConfig(1500, "", []string{
		"any:53",
		"8.8.8.8:53",
		"udp://1.1.1.1:53",
		"tcp://8.8.8.8:53",
		state.GetDnsServerAddress() + ":53",
		"9.9.9.9:5353",
		"[2606:4700:4700::1111]:53",
	})
	if err != nil {
		t.Fatalf("BuildInheritedConfig failed: %v", err)
	}
	wantDNS := []string{state.GetDnsServerAddress(), "8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"}
	if !slices.Equal(cfg.DNS, wantDNS) {
		t.Fatalf("DNS = %v, want %v", cfg.DNS, wantDNS)
	}
}
