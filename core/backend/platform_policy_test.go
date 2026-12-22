package backend

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"testing"
	"time"
)

type policyHostEngine struct{ commandHostEngine }

func (h policyHostEngine) SystemDNS(ctx context.Context, values []string) error {
	return h.step(ctx, "dns."+values[0])
}
func (h policyHostEngine) ResetNetwork(ctx context.Context) error {
	return h.step(ctx, "network.reset")
}
func (h policyHostEngine) ScreenActive(ctx context.Context, value bool) error {
	return h.step(ctx, "screen."+strconv.FormatBool(value))
}
func (h policyHostEngine) Awake(ctx context.Context, value bool) error {
	return h.step(ctx, "awake."+strconv.FormatBool(value))
}
func (h policyHostEngine) ProbeHealth(ctx context.Context) (bool, error) {
	return true, h.step(ctx, "health.probe")
}

func TestPlatformPolicyRetainsHeadlessScreenAndNetworkBehavior(t *testing.T) {
	h := newHost()
	nodes := newNodeHost()
	b, err := Open(newStore(t), h, policyHostEngine{commandHostEngine{hostEngine{h}}}, nil, hostPlatform{h}, NodeOptions{Adapter: nodes, Inspection: nodes, Cache: nodes, ABI: "host", Now: nodes.now, ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	run := func(id, method string, input Input) {
		t.Helper()
		if _, err := b.Submit(Request{APIVersion: 1, OperationID: id, Method: method, Input: input}); err != nil {
			t.Fatal(err)
		}
		if _, err := b.Await(context.Background(), id); err != nil {
			t.Fatal(err)
		}
	}
	command := func(id string, event *PlatformEvent) {
		t.Helper()
		method := "platform.tick"
		var params json.RawMessage
		if event != nil {
			method = "platform.event"
			params, _ = json.Marshal(event)
		}
		if _, err := b.SubmitEngineCommand(id, EngineCommand{Method: method, Params: params}); err != nil {
			t.Fatal(err)
		}
		if _, err := b.Await(context.Background(), id); err != nil {
			t.Fatal(err)
		}
	}
	count := func(name string) int {
		h.mu.Lock()
		defer h.mu.Unlock()
		result := 0
		for _, call := range h.calls {
			if call == name {
				result++
			}
		}
		return result
	}
	run("connect", "connect", Input(`{"nodes":[]}`))
	command("network1", &PlatformEvent{Sequence: 2, Kind: "network", Available: true, Validated: true, DNS: []string{"1.1.1.1"}, Scope: "wifi", NetworkHandle: 16})
	command("same-network", &PlatformEvent{Sequence: 3, Kind: "network", Available: true, Validated: true, DNS: []string{"1.1.1.1"}, Scope: "wifi", NetworkHandle: 16})
	command("old-network", &PlatformEvent{Sequence: 1, Kind: "network", Available: true, DNS: []string{"8.8.8.8"}, Scope: "old"})
	if count("network.reset") != 1 || count("health.probe") != 1 || count("dns.8.8.8.8") != 0 {
		t.Fatal("network burst or obsolete observation triggered work")
	}
	nodes.advance(6 * time.Second)
	command("wifi-handover", &PlatformEvent{Sequence: 4, Kind: "network", Available: true, Validated: true, DNS: []string{"1.1.1.1"}, Scope: "wifi", NetworkHandle: 17})
	command("same-wifi-again", &PlatformEvent{Sequence: 5, Kind: "network", Available: true, Validated: true, DNS: []string{"1.1.1.1"}, Scope: "wifi", NetworkHandle: 17})
	if count("network.reset") != 2 || count("health.probe") != 1 {
		t.Fatal("Wi-Fi handover with unchanged DNS must reset once without bypassing probe throttling")
	}
	command("dark", &PlatformEvent{Sequence: 4, Kind: "screen", ScreenOn: false})
	nodes.advance(121 * time.Second)
	command("grace-expired", nil)
	if count("awake.false") != 1 {
		t.Fatal("screen-off grace did not release wake lock")
	}
	nodes.advance(16 * time.Minute)
	command("sleeping-watchdog", nil)
	if count("health.probe") != 1 {
		t.Fatal("standby woke the radio")
	}
	command("screen-on", &PlatformEvent{Sequence: 5, Kind: "screen", ScreenOn: true})
	if count("health.probe") != 2 {
		t.Fatal("screen-on did not catch up a missed health check")
	}
	command("doze", &PlatformEvent{Sequence: 6, Kind: "screen", ScreenOn: true, Dozing: true})
	if count("awake.false") != 2 {
		t.Fatal("Doze did not release wake lock immediately")
	}
	run("stop", "stop", nil)
	before := count("network.reset")
	command("stopped-network", &PlatformEvent{Sequence: 7, Kind: "network", Available: true, Validated: true, DNS: []string{"9.9.9.9"}, Scope: "cellular"})
	if count("network.reset") != before || b.Snapshot().DesiredRunning {
		t.Fatal("OS event resurrected stopped runtime")
	}
	run("resume-in-doze", "start", nil)
	if count("awake.false") != 3 {
		t.Fatal("normal start ignored retained Doze observation")
	}
}

// The host reports facts only. A late service teardown cannot override a new
// user stop; permission loss durably stops instead of looping recovery.
type permissionPlatform struct {
	hostPlatform
	allowed bool
}

func (p permissionPlatform) VPNPermission(context.Context) (bool, error) { return p.allowed, nil }
func TestServiceLossAndRevocationUseCommonRecoveryAndRespectStop(t *testing.T) {
	h := newHost()
	platform := permissionPlatform{hostPlatform{h}, false}
	b, err := Open(newStore(t), h, policyHostEngine{commandHostEngine{hostEngine{h}}}, hostTransports{h}, platform)
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	run(t, b, "start", "connect", `{"nodes":[]}`)
	h.mu.Lock()
	h.states["platform"] = false
	h.mu.Unlock()
	if err = b.coordinator.platformLost(context.Background(), b, "lost-service", false); err != nil {
		t.Fatal(err)
	}
	if b.Snapshot().Observed.State != "running" {
		t.Fatal("service loss did not rebuild committed plan")
	}
	h.mu.Lock()
	h.states["platform"] = false
	h.mu.Unlock()
	if err = b.coordinator.platformLost(context.Background(), b, "revoked", true); err != nil {
		t.Fatal(err)
	}
	if b.Snapshot().DesiredRunning || b.Snapshot().Observed.State != "stopped" {
		t.Fatal("permission loss did not persist stop")
	}
	generation := b.Snapshot().Generation
	if err = b.coordinator.platformLost(context.Background(), b, "late-destroy", false); err != nil {
		t.Fatal(err)
	}
	if b.Snapshot().Generation != generation {
		t.Fatal("late destruction resurrected stopped runtime")
	}
}

func TestRevocationStopsDespitePermissionAndStaleObservation(t *testing.T) {
	for _, observedRunning := range []bool{false, true} {
		t.Run(strconv.FormatBool(observedRunning), func(t *testing.T) {
			store := newStore(t)
			h := newHost()
			// Android may still report permission during a handover. The revoke
			// event itself must win, even if a recovery already recreated the TUN.
			platform := permissionPlatform{hostPlatform{h}, true}
			b, err := Open(store, h, policyHostEngine{commandHostEngine{hostEngine{h}}}, hostTransports{h}, platform)
			if err != nil {
				t.Fatal(err)
			}
			defer b.Close()
			run(t, b, "start", "connect", `{"nodes":[]}`)
			h.mu.Lock()
			h.states["platform"] = observedRunning
			h.mu.Unlock()
			if err = b.coordinator.platformLost(context.Background(), b, "handover", true); err != nil {
				t.Fatal(err)
			}
			if s := b.Snapshot(); s.DesiredRunning || s.AppliedRunning || s.Observed.State != "stopped" {
				t.Fatal("VPN revocation retained running intent", s)
			}
			if err = b.coordinator.platformLost(context.Background(), b, "late-destroy", false); err != nil {
				t.Fatal(err)
			}
			if err = b.Close(); err != nil {
				t.Fatal(err)
			}
			reopened := openHost(t, store, newHost())
			run(t, reopened, "sticky-recovery", "recover", "")
			if s := reopened.Snapshot(); s.DesiredRunning || s.AppliedRunning || s.Observed.State != "stopped" {
				t.Fatal("cold recovery reclaimed revoked VPN", s)
			}
			run(t, reopened, "explicit-start", "start", "")
			if reopened.Snapshot().Observed.State != "running" {
				t.Fatal("revocation prevented a later explicit start")
			}
		})
	}
}

func TestRevocationPreemptsInFlightRestartAndRecovery(t *testing.T) {
	for _, source := range []string{"restart", "recovery"} {
		t.Run(source, func(t *testing.T) {
			h := newHost()
			b, err := Open(newStore(t), h, policyHostEngine{commandHostEngine{hostEngine{h}}}, hostTransports{h}, permissionPlatform{hostPlatform{h}, true})
			if err != nil {
				t.Fatal(err)
			}
			defer b.Close()
			run(t, b, "start", "connect", `{"nodes":[]}`)
			h.mu.Lock()
			h.block, h.entered, h.release = "compile", make(chan struct{}), make(chan struct{})
			if source == "recovery" {
				h.states["platform"] = false
			}
			h.mu.Unlock()
			defer close(h.release)
			if source == "restart" {
				_, err = b.Submit(Request{APIVersion: 1, OperationID: "restart", Method: "restart", Input: Input(`{"nodes":[]}`)})
			} else {
				err = b.NotifyPlatform(PlatformEvent{Kind: "service", Sequence: 1})
			}
			if err != nil {
				t.Fatal(err)
			}
			ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
			defer cancel()
			select {
			case <-h.entered:
			case <-ctx.Done():
				t.Fatal("operation did not enter preparation")
			}
			operation := b.Snapshot().OperationID
			h.mu.Lock()
			h.states["platform"] = false
			h.mu.Unlock()
			events, detach := b.Subscribe(16)
			defer detach()
			if err = b.NotifyPlatform(PlatformEvent{Kind: "revoked", Sequence: 2}); err != nil {
				t.Fatal(err)
			}
			if b.Snapshot().DesiredRunning {
				t.Fatal("revocation did not durably accept Stop")
			}
			for {
				select {
				case event := <-events:
					if s := event.Snapshot; !s.DesiredRunning && !s.AppliedRunning && s.Observed.State == "stopped" {
						receipt, err := b.Await(ctx, operation)
						if err == nil || receipt.Status != "cancelled" {
							t.Fatal("revocation did not cancel operation", receipt, err)
						}
						return
					}
				case <-ctx.Done():
					t.Fatal("VPN revocation waited for in-flight preparation")
				}
			}
		})
	}
}

func TestPlatformRetryBackoffIsBounded(t *testing.T) {
	for failures, expected := range map[int]time.Duration{1: time.Second, 2: 2 * time.Second, 5: 16 * time.Second, 9: 256 * time.Second, 10: platformRetryLimit, 1000: platformRetryLimit} {
		if delay := platformRetryDelay(failures); delay != expected {
			t.Fatalf("failure %d retried after %v, expected %v", failures, delay, expected)
		}
	}
}

// Retried OS effects run through the command queue but neither rewrite the
// state document nor evict the receipts of user commands.
func TestFailingSystemPlatformEffectsKeepUserReceipts(t *testing.T) {
	h := newHost()
	nodes := newNodeHost()
	store := newStore(t)
	b, err := Open(store, h, policyHostEngine{commandHostEngine{hostEngine{h}}}, nil, hostPlatform{h}, NodeOptions{Adapter: nodes, Inspection: nodes, Cache: nodes, ABI: "host", Now: nodes.now, ManualTicks: true})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	run(t, b, "user", "apply", `{"nodes":[]}`)
	before, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	for i := range 200 {
		h.mu.Lock()
		h.fail = "screen.false"
		h.mu.Unlock()
		params, _ := json.Marshal(PlatformEvent{Sequence: uint64(i + 1), Kind: "screen", ScreenOn: false})
		if err := b.runSystemCommand(context.Background(), fmt.Sprintf("system-%d", i), EngineCommand{Method: "platform.event", Params: params}); err == nil {
			t.Fatal("injected platform failure was not reported")
		}
	}
	after, err := store.Load()
	if err != nil || after.Sequence != before.Sequence {
		t.Fatalf("retried system effects rewrote backend state: %d -> %d %v", before.Sequence, after.Sequence, err)
	}
	if receipt, err := b.Operation("user"); err != nil || receipt.Status != "succeeded" {
		t.Fatalf("system effects evicted a user receipt: %+v %v", receipt, err)
	}
}

func TestOnDemandExcludeSSIDsSuspendsAndResumesInBackend(t *testing.T) {
	h := newHost()
	b, err := Open(newStore(t), h, policyHostEngine{commandHostEngine{hostEngine{h}}}, hostTransports{h}, hostPlatform{h})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()

	waitFor := func(desc string, cond func(Snapshot) bool) Snapshot {
		t.Helper()
		deadline := time.Now().Add(3 * time.Second)
		for time.Now().Before(deadline) {
			snap := b.Snapshot()
			if cond(snap) {
				return snap
			}
			time.Sleep(10 * time.Millisecond)
		}
		t.Fatalf("timed out waiting for %s; snapshot=%+v", desc, b.Snapshot())
		return Snapshot{}
	}

	const planJSON = `{"config":{"mode":"rule"},"patch":{"mode":"rule"},"excludeSSIDs":["HomeWiFi"],"nodes":[]}`
	// 1. Start VPN on mobile network -> running, not suspended.
	if err := b.NotifyPlatform(PlatformEvent{Sequence: 1, Kind: "network", Available: true, Validated: true, Scope: "cell-1", Transport: "cellular"}); err != nil {
		t.Fatal(err)
	}
	run(t, b, "connect-cell", "connect", planJSON)
	if snap := b.Snapshot(); !snap.DesiredRunning || !snap.AppliedRunning || snap.Suspended || snap.Observed.State != "running" {
		t.Fatalf("expected running on cellular, got %+v", snap)
	}

	// 2. Join excluded Wi-Fi -> auto-suspends without losing DesiredRunning.
	if err := b.NotifyPlatform(PlatformEvent{Sequence: 2, Kind: "network", Available: true, Validated: true, Scope: "wifi-home", Transport: "wifi", SSID: "HomeWiFi"}); err != nil {
		t.Fatal(err)
	}
	snap := waitFor("auto-suspend on HomeWiFi", func(s Snapshot) bool {
		return s.DesiredRunning && !s.AppliedRunning && s.Suspended && s.Observed.State == "stopped" && s.NetworkSSID == "HomeWiFi" && s.NetworkTransport == "wifi"
	})
	if snap.NetworkSSID != "HomeWiFi" {
		t.Fatalf("expected SSID HomeWiFi, got %+v", snap)
	}

	// 3. A service-lost notification while intentionally suspended must not restart VPN.
	if err := b.NotifyPlatform(PlatformEvent{Sequence: 3, Kind: "service"}); err != nil {
		t.Fatal(err)
	}
	time.Sleep(50 * time.Millisecond)
	if snap := b.Snapshot(); !snap.DesiredRunning || snap.AppliedRunning || !snap.Suspended {
		t.Fatalf("service event falsely resumed suspended VPN: %+v", snap)
	}

	// 4. Leave excluded Wi-Fi -> auto-resumes VPN.
	if err := b.NotifyPlatform(PlatformEvent{Sequence: 4, Kind: "network", Available: true, Validated: true, Scope: "cell-2", Transport: "cellular", SSID: ""}); err != nil {
		t.Fatal(err)
	}
	waitFor("auto-resume after leaving HomeWiFi", func(s Snapshot) bool {
		return s.DesiredRunning && s.AppliedRunning && !s.Suspended && s.Observed.State == "running" && s.NetworkSSID == ""
	})

	// 5. Explicitly stop while on excluded Wi-Fi -> leaving Wi-Fi must NOT auto-start.
	if err := b.NotifyPlatform(PlatformEvent{Sequence: 5, Kind: "network", Available: true, Validated: true, Scope: "wifi-home", Transport: "wifi", SSID: "HomeWiFi"}); err != nil {
		t.Fatal(err)
	}
	waitFor("re-suspend on HomeWiFi", func(s Snapshot) bool { return s.Suspended && !s.AppliedRunning })
	run(t, b, "user-stop", "stop", "")
	if snap := b.Snapshot(); snap.DesiredRunning || snap.AppliedRunning || snap.Suspended {
		t.Fatalf("expected clean stop, got %+v", snap)
	}
	if err := b.NotifyPlatform(PlatformEvent{Sequence: 6, Kind: "network", Available: true, Validated: true, Scope: "cell-3", Transport: "cellular"}); err != nil {
		t.Fatal(err)
	}
	time.Sleep(50 * time.Millisecond)
	if snap := b.Snapshot(); snap.DesiredRunning || snap.AppliedRunning || snap.Suspended {
		t.Fatalf("stopped VPN unexpectedly resumed after leaving excluded SSID: %+v", snap)
	}
}

func TestOnDemandCheckIsDeferredWhileCommandRuns(t *testing.T) {
	h := newHost()
	b, err := Open(newStore(t), h, policyHostEngine{commandHostEngine{hostEngine{h}}}, hostTransports{h}, hostPlatform{h})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	const planJSON = `{"config":{"mode":"rule"},"patch":{"mode":"rule"},"excludeSSIDs":["HomeWiFi"],"nodes":[]}`
	run(t, b, "connect", "connect", planJSON)

	h.mu.Lock()
	h.block = "compile"
	h.entered = make(chan struct{})
	h.release = make(chan struct{})
	h.mu.Unlock()
	if _, err := b.Submit(Request{APIVersion: APIVersion, OperationID: "slow", Method: "apply", Input: Input(planJSON)}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-h.entered:
	case <-time.After(5 * time.Second):
		t.Fatal("apply did not start")
	}
	// The active command may fail without applying the latest network, so the
	// platform loop must keep the event and retry instead of dropping it.
	if err := b.coordinator.reconcileSuspend(context.Background(), b); !errors.Is(err, errSuspendDeferred) {
		t.Fatalf("On-Demand check during an active command returned %v", err)
	}
	close(h.release)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if _, err := b.Await(ctx, "slow"); err != nil {
		t.Fatal(err)
	}
}
