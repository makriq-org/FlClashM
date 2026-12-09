// Package isolation enforces the Android VPN's app access policy a second time,
// inside the TUN listener. It is engine-independent so the policy can be tested
// without Android or mihomo.
package isolation

import (
	"net/netip"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// Mode is the compiled tun.app-isolation value.
type Mode string

const (
	// Off keeps only Android's own VpnService routing policy.
	Off Mode = "off"
	// Balanced rejects known disallowed apps while allowing flows whose owner
	// Android cannot attribute (short-lived UDP/DNS, work profiles, tethering,
	// ICMP). When no per-app split-tunneling rules are active, Balanced takes a
	// zero-cost fast path.
	Balanced Mode = "balanced"
	// Strict rejects known disallowed apps and every unattributable flow
	// (TCP, UDP, and ICMP).
	Strict Mode = "strict"
)

// Default is the compatibility mode used when neither the profile nor the user
// asks for one.
const Default = Balanced

const (
	androidPerUserRange = 100000
	udpCacheTTL         = 3 * time.Second
	maxUDPCacheEntries  = 2048
	failureWindow       = 30 * time.Second
)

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

// Access is the VpnService policy applied to the running tunnel.
type Access struct {
	Enabled     bool
	HasAppRules bool
	AcceptMode  bool
	Accept      []string
	Reject      []string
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
	Mode   Mode
	Access Access
}

// systemExempt lists Android OS app IDs (uid % 100000) whose traffic must
// survive the app policy across primary and secondary/work-profile users.
var systemExempt = map[int]bool{
	0:    true, // AID_ROOT: netd/kernel-assisted sockets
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

func isSystemExempt(uid int) bool {
	return uid >= 0 && systemExempt[uid%androidPerUserRange]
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

type udpFlowKey struct {
	src netip.AddrPort
	dst netip.AddrPort
}

type udpCacheEntry struct {
	allowed   bool
	expiresAt time.Time
}

type lookupFailure struct {
	at      time.Time
	message string
	count   uint64
}

// Guard applies one policy to TUN flows. Safe for concurrent use.
type Guard struct {
	resolver   Resolver
	now        func() time.Time
	current    atomic.Pointer[Policy]
	denied     atomic.Uint64
	failure    atomic.Pointer[lookupFailure]
	capability atomic.Pointer[string]

	udpMu    sync.RWMutex
	udpCache map[udpFlowKey]udpCacheEntry
}

func NewGuard(policy Policy, resolver Resolver) *Guard {
	g := &Guard{
		resolver: resolver,
		now:      time.Now,
		udpCache: make(map[udpFlowKey]udpCacheEntry),
	}
	g.current.Store(&policy)
	g.SetCapability("android")
	return g
}

func (g *Guard) Enabled() bool { return g.current.Load().Mode != Off }

// SetCapability records the host's ownership-resolution quality ("android" on
// API 29+, "procfs" on older releases, "none" if unavailable).
func (g *Guard) SetCapability(value string) {
	value = strings.TrimSpace(value)
	if value == "" {
		value = "android"
	}
	g.capability.Store(&value)
}

// Update replaces the policy for subsequent packets and clears cached UDP
// decisions so policy changes take effect immediately.
func (g *Guard) Update(policy Policy) {
	g.current.Store(&policy)
	g.failure.Store(nil)
	g.udpMu.Lock()
	clear(g.udpCache)
	g.udpMu.Unlock()
}

// FastCheckUDP resolves UDP flows without blocking whenever the current policy
// needs no lookup or a fresh cached decision exists. When decided is false,
// the caller should perform Check asynchronously off the TUN reader loop.
func (g *Guard) FastCheckUDP(source, destination netip.AddrPort) (allowed bool, decided bool) {
	policy := g.current.Load()
	if policy.Mode == Off || (policy.Mode == Balanced && !policy.Access.HasAppRules) {
		return true, true
	}
	key := udpFlowKey{src: normalizeAddrPort(source), dst: normalizeAddrPort(destination)}
	now := g.now()
	g.udpMu.RLock()
	entry, ok := g.udpCache[key]
	g.udpMu.RUnlock()
	if !ok || !now.Before(entry.expiresAt) {
		return false, false
	}
	if !entry.allowed {
		g.denied.Add(1)
	}
	return entry.allowed, true
}

// Check reports whether traffic arriving on the TUN may use it.
func (g *Guard) Check(protocol string, source, destination netip.AddrPort) bool {
	policy := g.current.Load()
	if policy.Mode == Off {
		return true
	}
	if policy.Mode == Balanced && !policy.Access.HasAppRules {
		return true
	}

	var allow bool
	switch protocol {
	case "tcp":
		allow, _ = g.flowAllowed(policy, protocol, source, destination)
	case "udp":
		if cached, ok := g.FastCheckUDP(source, destination); ok {
			return cached
		}
		var cacheable bool
		allow, cacheable = g.flowAllowed(policy, protocol, source, destination)
		if cacheable {
			g.storeUDPCache(source, destination, allow)
		}
	default:
		// ICMP has no per-socket owner in Android: allowed in balanced, blocked in strict.
		allow = policy.Mode != Strict
	}
	if !allow {
		g.denied.Add(1)
	}
	return allow
}

func (g *Guard) flowAllowed(p *Policy, protocol string, source, destination netip.AddrPort) (allowed bool, cacheable bool) {
	owner, ok := g.owner(protocol, source, destination)
	if ok && owner.Known {
		if isSystemExempt(owner.UID) {
			return true, true
		}
		return p.Access.Permits(owner), true
	}
	// Do not cache lookup errors so recovery is immediate once lookups succeed.
	return p.Mode != Strict, ok
}

func (g *Guard) storeUDPCache(source, destination netip.AddrPort, allowed bool) {
	key := udpFlowKey{src: normalizeAddrPort(source), dst: normalizeAddrPort(destination)}
	now := g.now()
	expiresAt := now.Add(udpCacheTTL)
	g.udpMu.Lock()
	if len(g.udpCache) >= maxUDPCacheEntries {
		for k, entry := range g.udpCache {
			if !now.Before(entry.expiresAt) {
				delete(g.udpCache, k)
			}
		}
		if len(g.udpCache) >= maxUDPCacheEntries {
			clear(g.udpCache)
		}
	}
	g.udpCache[key] = udpCacheEntry{allowed: allowed, expiresAt: expiresAt}
	g.udpMu.Unlock()
}

func normalizeAddrPort(ap netip.AddrPort) netip.AddrPort {
	return netip.AddrPortFrom(ap.Addr().Unmap(), ap.Port())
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
	return owner, true
}

func (g *Guard) fail(err error) {
	now := g.now()
	for {
		previous := g.failure.Load()
		next := &lookupFailure{at: now, message: err.Error(), count: 1}
		if previous != nil && now.Sub(previous.at) < failureWindow {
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
	if failure := g.failure.Load(); failure != nil && g.now().Sub(failure.at) < failureWindow {
		stats.Failures = failure.count
		stats.LastError = failure.message
	}
	if capability := g.capability.Load(); capability != nil {
		stats.Capability = *capability
	}
	return stats
}
