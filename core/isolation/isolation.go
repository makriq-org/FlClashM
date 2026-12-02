// Package isolation enforces the Android VPN's app access policy a second time,
// inside the TUN reader. It is engine-independent so the policy can be tested
// without Android or mihomo.
package isolation

import (
	"net/netip"
	"strings"
	"sync/atomic"
	"time"
)

// Mode is the compiled tun.app-isolation value.
type Mode string

const (
	// Off keeps only Android's own VpnService routing policy.
	Off Mode = "off"
	// Balanced rejects known disallowed apps and unattributable TCP and UDP from
	// the tunnel’s own addresses, while leaving ICMP and forwarded clients.
	Balanced Mode = "balanced"
	// Strict also rejects every unattributable flow, whatever protocol or
	// source address it uses.
	Strict Mode = "strict"
)

// Default is the compatibility mode used when neither the profile nor the user
// asks for one.
const Default = Balanced

func ParseMode(value string) (Mode, bool) {
	mode := Mode(strings.ToLower(strings.TrimSpace(value)))
	switch mode {
	case Off, Balanced, Strict:
		return mode, true
	}
	return "", false
}

// Owner distinguishes a resolved socket owner from a flow Android cannot
// attribute. Known owners carry the UID and every package that shares it.
type Owner struct {
	Known    bool
	UID      int
	Packages []string
}

// Resolver attributes one TUN flow. protocol is "tcp" or "udp"; ICMP has no
// per-socket Android API and is never resolved.
type Resolver interface {
	Resolve(protocol string, source, destination netip.AddrPort) (Owner, error)
}

// Access is the VpnService policy actually applied to the running tunnel.
type Access struct {
	Enabled    bool
	AcceptMode bool
	Accept     []string
	Reject     []string
}

// Permits applies the policy to every package sharing the owner's UID.
func (a Access) Permits(owner Owner) bool {
	if !a.Enabled {
		return true
	}
	if a.AcceptMode {
		for _, name := range owner.Packages {
			if contains(a.Accept, name) {
				return true
			}
		}
		return false
	}
	for _, name := range owner.Packages {
		if contains(a.Reject, name) {
			return false
		}
	}
	return true
}

func contains(values []string, target string) bool {
	for _, value := range values {
		if value == target {
			return true
		}
	}
	return false
}

// Policy is one immutable enforcement snapshot.
type Policy struct {
	Mode    Mode
	Access  Access
	TunAddr []netip.Addr
}

// systemExempt lists Android services whose traffic must survive both the app
// policy and the unattributable-owner check. Each entry is needed by the OS:
// root-owned netd sockets, system_server connectivity, telephony/IMS calls,
// Bluetooth and Wi-Fi tethering, the VPN framework, mDNS discovery, the two DNS
// daemons, and NetworkStack validation. Services that never originate tunnel
// traffic (logd, GPS, credstore, shell, nobody) are not exempt: dropping them
// weakens nothing but would hide real misroutes.
var systemExempt = map[int]bool{
	0:    true, // AID_ROOT: netd/kernel-assisted sockets on behalf of apps
	1000: true, // AID_SYSTEM: system_server, SystemUI
	1001: true, // AID_RADIO: telephony, IMS/VoLTE calls
	1002: true, // AID_BLUETOOTH: Bluetooth tethering
	1010: true, // AID_WIFI: Wi-Fi hotspot subsystem
	1016: true, // AID_VPN: Android VPN framework and tethering
	1020: true, // AID_MDNSR: multicast DNS service discovery
	1051: true, // AID_DNS: netd DNS resolution
	1052: true, // AID_DNS_TETHER: dnsmasq for hotspot clients
	1073: true, // AID_NETWORK_STACK: connectivity validation
}

// Stats reports how the applied policy has behaved, for user-visible
// diagnostics.
type Stats struct {
	Mode       Mode
	Failures   uint64
	Denied     uint64
	LastError  string
	Capability string
}

// Guard applies one policy to TUN flows. Safe for concurrent use.
type Guard struct {
	resolver   Resolver
	current    atomic.Pointer[Policy]
	denied     atomic.Uint64
	failure    atomic.Pointer[lookupFailure]
	capability atomic.Pointer[string]
}

type lookupFailure struct {
	at      time.Time
	message string
	count   uint64
}

func NewGuard(policy Policy, resolver Resolver) *Guard {
	g := &Guard{resolver: resolver}
	g.current.Store(&policy)
	g.SetCapability("android")
	return g
}

func (g *Guard) Enabled() bool { return g.current.Load().Mode != Off }

// SetCapability records the host's ownership-resolution quality ("android" on
// API 29+, "procfs" on older releases).
func (g *Guard) SetCapability(value string) {
	value = strings.TrimSpace(value)
	if value == "" {
		value = "android"
	}
	g.capability.Store(&value)
}

// Update replaces the policy for subsequent packets.
func (g *Guard) Update(policy Policy) {
	g.current.Store(&policy)
	g.failure.Store(nil)
}

// Check reports whether traffic arriving on the TUN may use it. A UDP
// endpoint tuple can be reused by another socket, so each datagram is checked.
func (g *Guard) Check(protocol string, source, destination netip.AddrPort) bool {
	policy := g.current.Load()
	if policy.Mode == Off {
		return true
	}

	allow := policy.Mode != Strict
	if protocol == "tcp" || protocol == "udp" {
		allow = g.flowAllowed(policy, protocol, source, destination)
	}
	if !allow {
		g.denied.Add(1)
	}
	return allow
}

func (g *Guard) flowAllowed(p *Policy, protocol string, source, destination netip.AddrPort) bool {
	owner, known := g.owner(protocol, source, destination)
	if known && owner.Known {
		if systemExempt[owner.UID] {
			return true
		}
		return p.Access.Permits(owner)
	}
	if p.Mode == Strict {
		return false
	}
	// Android can withhold the UID of an excluded app. Require attribution
	// for TCP and UDP from the local tunnel addresses. Preserve forwarding
	// from other addresses in balanced mode.
	return !p.ownsTunAddress(source.Addr())
}

func (p *Policy) ownsTunAddress(addr netip.Addr) bool {
	addr = addr.Unmap()
	for _, own := range p.TunAddr {
		if own.Unmap() == addr {
			return true
		}
	}
	return false
}

func (g *Guard) owner(protocol string, source, destination netip.AddrPort) (Owner, bool) {
	if g.resolver == nil {
		return Owner{}, false
	}
	owner, err := g.resolver.Resolve(protocol, source, destination)
	if err != nil {
		g.fail(err)
		return Owner{}, false
	}
	if owner.Known {
		g.failure.Store(nil)
	}
	return owner, true
}

func (g *Guard) fail(err error) {
	for {
		previous := g.failure.Load()
		next := &lookupFailure{at: time.Now(), message: err.Error(), count: 1}
		if previous != nil {
			next.count = previous.count + 1
		}
		if g.failure.CompareAndSwap(previous, next) {
			return
		}
	}
}

// Stats is a point-in-time diagnostic snapshot.
func (g *Guard) Stats() Stats {
	stats := Stats{Mode: g.current.Load().Mode, Denied: g.denied.Load()}
	if failure := g.failure.Load(); failure != nil && time.Since(failure.at) < 10*time.Second {
		stats.Failures = failure.count
		stats.LastError = failure.message
	}
	if capability := g.capability.Load(); capability != nil {
		stats.Capability = *capability
	}
	return stats
}
