package isolation

import (
	"errors"
	"net/netip"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type stubResolver struct {
	owner Owner
	err   error
	calls atomic.Int64
	fn    func(protocol string, source, destination netip.AddrPort) (Owner, error)
}

func (s *stubResolver) Resolve(protocol string, source, destination netip.AddrPort) (Owner, error) {
	s.calls.Add(1)
	if s.fn != nil {
		return s.fn(protocol, source, destination)
	}
	return s.owner, s.err
}

var (
	tunSrc = netip.MustParseAddrPort("172.19.0.1:53000")
	dst    = netip.MustParseAddrPort("1.1.1.1:443")
)

func TestBalancedFastPathSkipsLookupWithoutAppRules(t *testing.T) {
	resolver := &stubResolver{owner: Owner{Known: true, UID: 10100, Packages: []string{"com.makriq.flclash"}}}
	guard := NewGuard(Policy{
		Mode: Balanced,
		Access: Access{
			Enabled:     true,
			HasAppRules: false,
			Reject:      []string{"com.makriq.flclash"},
		},
	}, resolver)

	if allowed, decided := guard.FastCheckUDP(tunSrc, dst); !decided || !allowed {
		t.Fatalf("FastCheckUDP = (%t, %t), want (true, true)", allowed, decided)
	}
	if !guard.Check("tcp", tunSrc, dst) || !guard.Check("udp", tunSrc, dst) || !guard.Check("icmp", tunSrc, dst) {
		t.Fatal("balanced without app rules should allow traffic via fast path")
	}
	if resolver.calls.Load() != 0 {
		t.Fatalf("expected 0 resolver calls on fast path, got %d", resolver.calls.Load())
	}
}

func TestBalancedRejectsKnownDisallowedAndAllowsUnknown(t *testing.T) {
	disallowed := &stubResolver{owner: Owner{Known: true, UID: 10200, Packages: []string{"com.bank.app"}}}
	policy := Policy{
		Mode: Balanced,
		Access: Access{
			Enabled:     true,
			HasAppRules: true,
			Reject:      []string{"com.bank.app"},
		},
	}

	guard := NewGuard(policy, disallowed)
	if guard.Check("tcp", tunSrc, dst) {
		t.Fatal("known disallowed TCP must be rejected")
	}
	if guard.Check("udp", tunSrc, dst) {
		t.Fatal("known disallowed UDP must be rejected")
	}

	unknown := &stubResolver{owner: Owner{Known: false}}
	guard = NewGuard(policy, unknown)
	if !guard.Check("tcp", tunSrc, dst) || !guard.Check("udp", tunSrc, dst) || !guard.Check("icmp", tunSrc, dst) {
		t.Fatal("balanced mode must allow unknown TCP, UDP, and ICMP")
	}

	failing := &stubResolver{err: errors.New("binder timeout")}
	guard = NewGuard(policy, failing)
	if !guard.Check("tcp", tunSrc, dst) || !guard.Check("udp", tunSrc, dst) {
		t.Fatal("balanced mode must allow flows when lookup errors")
	}
}

func TestStrictRejectsUnknownAndErrors(t *testing.T) {
	policy := Policy{
		Mode: Strict,
		Access: Access{
			Enabled:     true,
			HasAppRules: true,
			Reject:      []string{"com.bank.app"},
		},
	}

	unknown := NewGuard(policy, &stubResolver{owner: Owner{Known: false}})
	if unknown.Check("tcp", tunSrc, dst) || unknown.Check("udp", tunSrc, dst) || unknown.Check("icmp", tunSrc, dst) {
		t.Fatal("strict mode must reject unknown TCP, UDP, and ICMP")
	}

	allowed := NewGuard(policy, &stubResolver{owner: Owner{Known: true, UID: 10201, Packages: []string{"com.browser"}}})
	if !allowed.Check("tcp", tunSrc, dst) || !allowed.Check("udp", tunSrc, dst) {
		t.Fatal("strict mode must allow known permitted app")
	}
}

func TestSharedUIDAndAcceptMode(t *testing.T) {
	shared := Owner{Known: true, UID: 10300, Packages: []string{"com.allowed", "com.blocked"}}

	rejectPolicy := Policy{
		Mode:   Balanced,
		Access: Access{Enabled: true, HasAppRules: true, Reject: []string{"com.blocked"}},
	}
	if NewGuard(rejectPolicy, &stubResolver{owner: shared}).Check("tcp", tunSrc, dst) {
		t.Fatal("shared UID containing a rejected package must be rejected")
	}

	acceptPolicy := Policy{
		Mode:   Balanced,
		Access: Access{Enabled: true, HasAppRules: true, AcceptMode: true, Accept: []string{"com.allowed"}},
	}
	if !NewGuard(acceptPolicy, &stubResolver{owner: shared}).Check("tcp", tunSrc, dst) {
		t.Fatal("shared UID containing an accepted package must be permitted")
	}

	other := Owner{Known: true, UID: 10301, Packages: []string{"com.other"}}
	if NewGuard(acceptPolicy, &stubResolver{owner: other}).Check("tcp", tunSrc, dst) {
		t.Fatal("package outside accept list must be rejected")
	}
}

func TestSystemExemptIncludesMultiUserWorkProfile(t *testing.T) {
	policy := Policy{
		Mode:   Strict,
		Access: Access{Enabled: true, HasAppRules: true, AcceptMode: true, Accept: []string{"com.only.this"}},
	}
	for _, uid := range []int{0, 1000, 1051, 1073, 1001000, 1001051, 1001073} {
		g := NewGuard(policy, &stubResolver{owner: Owner{Known: true, UID: uid}})
		if !g.Check("tcp", tunSrc, dst) {
			t.Fatalf("system UID %d must be exempt", uid)
		}
	}
	// Regular app in user 10 (1010200 % 100000 = 10200) must NOT be exempt.
	g := NewGuard(policy, &stubResolver{owner: Owner{Known: true, UID: 1010200, Packages: []string{"com.work.app"}}})
	if g.Check("tcp", tunSrc, dst) {
		t.Fatal("non-system work-profile UID must not be exempt")
	}
}

func TestUDPCacheAvoidsRepeatedLookupsAndResetsOnExpiryAndUpdate(t *testing.T) {
	now := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)
	resolver := &stubResolver{owner: Owner{Known: true, UID: 10400, Packages: []string{"com.browser"}}}
	policy := Policy{
		Mode:   Balanced,
		Access: Access{Enabled: true, HasAppRules: true, Reject: []string{"com.blocked"}},
	}
	guard := NewGuard(policy, resolver)
	guard.now = func() time.Time { return now }

	if _, decided := guard.FastCheckUDP(tunSrc, dst); decided {
		t.Fatal("first UDP packet must miss cache")
	}
	if !guard.Check("udp", tunSrc, dst) {
		t.Fatal("first UDP check should allow")
	}
	if resolver.calls.Load() != 1 {
		t.Fatalf("calls = %d, want 1", resolver.calls.Load())
	}

	// Repeated packets hit FastCheckUDP and Check without calling resolver.
	if allowed, decided := guard.FastCheckUDP(tunSrc, dst); !decided || !allowed {
		t.Fatalf("FastCheckUDP = (%t, %t), want (true, true)", allowed, decided)
	}
	if !guard.Check("udp", tunSrc, dst) {
		t.Fatal("cached UDP check should allow")
	}
	if resolver.calls.Load() != 1 {
		t.Fatalf("cached UDP must not re-resolve, got %d calls", resolver.calls.Load())
	}

	// Expiry triggers a fresh lookup.
	now = now.Add(udpCacheTTL + time.Millisecond)
	if _, decided := guard.FastCheckUDP(tunSrc, dst); decided {
		t.Fatal("expired UDP entry must miss cache")
	}
	if !guard.Check("udp", tunSrc, dst) || resolver.calls.Load() != 2 {
		t.Fatalf("expected re-resolve after TTL, calls = %d", resolver.calls.Load())
	}

	// Update immediately invalidates cached decisions.
	policy.Access.Reject = []string{"com.browser"}
	guard.Update(policy)
	if _, decided := guard.FastCheckUDP(tunSrc, dst); decided {
		t.Fatal("Update must clear UDP cache")
	}
	if guard.Check("udp", tunSrc, dst) {
		t.Fatal("updated policy must reject com.browser immediately")
	}
}

func TestLookupErrorsAreNotCachedAndPersistInStatsWindow(t *testing.T) {
	now := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)
	var failFirst atomic.Bool
	failFirst.Store(true)
	resolver := &stubResolver{
		fn: func(protocol string, source, destination netip.AddrPort) (Owner, error) {
			if failFirst.Swap(false) {
				return Owner{}, errors.New("ipc failed")
			}
			return Owner{Known: true, UID: 10500, Packages: []string{"com.browser"}}, nil
		},
	}
	guard := NewGuard(Policy{
		Mode:   Balanced,
		Access: Access{Enabled: true, HasAppRules: true, Reject: []string{"com.blocked"}},
	}, resolver)
	guard.now = func() time.Time { return now }

	if !guard.Check("udp", tunSrc, dst) {
		t.Fatal("balanced allows on lookup error")
	}
	// Next packet must NOT hit cache (error was not cached) and succeeds.
	if _, decided := guard.FastCheckUDP(tunSrc, dst); decided {
		t.Fatal("lookup error must not be cached")
	}
	if !guard.Check("udp", tunSrc, dst) {
		t.Fatal("subsequent lookup should succeed")
	}
	// Failure must remain visible within failureWindow even after a known lookup.
	stats := guard.Stats()
	if stats.Failures != 1 || stats.LastError != "ipc failed" {
		t.Fatalf("stats = %+v, want Failures=1 LastError=ipc failed", stats)
	}
	now = now.Add(failureWindow + time.Second)
	if stats := guard.Stats(); stats.Failures != 0 {
		t.Fatalf("expired failure should clear, got %+v", stats)
	}
}

func TestConcurrentCheckAndUpdateRace(t *testing.T) {
	resolver := &stubResolver{owner: Owner{Known: true, UID: 10600, Packages: []string{"com.browser"}}}
	policy := Policy{
		Mode:   Balanced,
		Access: Access{Enabled: true, HasAppRules: true, Reject: []string{"com.blocked"}},
	}
	guard := NewGuard(policy, resolver)
	var wg sync.WaitGroup
	for i := range 8 {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			src := netip.MustParseAddrPort("172.19.0.1:40000")
			for j := range 100 {
				if id == 0 && j%10 == 0 {
					guard.Update(policy)
				} else {
					guard.Check("udp", src, dst)
					guard.Check("tcp", src, dst)
				}
			}
		}(i)
	}
	wg.Wait()
}
