package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"core/backend"
)

func gatedProxy(name string, gate func(ctx context.Context) error) *testProxy {
	p := namedProxy(name)
	p.gate = gate
	return p
}

func lagging(lag time.Duration) func(ctx context.Context) error {
	return func(ctx context.Context) error {
		select {
		case <-time.After(lag):
			return nil
		case <-ctx.Done():
			return ctx.Err()
		}
	}
}

func laggingProxy(name string, lag time.Duration) *testProxy {
	return gatedProxy(name, lagging(lag))
}

func noContentAfterAMillisecond(w http.ResponseWriter, _ *http.Request) {
	time.Sleep(time.Millisecond)
	w.WriteHeader(http.StatusNoContent)
}

func balanceOver(t *testing.T, name string, members ...engineProxy) *testProxy {
	t.Helper()
	return &testProxy{
		name:    name,
		kind:    "LoadBalance",
		members: members,
	}
}

func selectorOver(t *testing.T, name string, members ...engineProxy) *testProxy {
	t.Helper()
	var pick engineProxy
	if len(members) > 0 {
		pick = members[0]
	}
	return &testProxy{
		name:    name,
		kind:    "Selector",
		members: members,
		pick:    pick,
	}
}

func testBalancer(t *testing.T, proxies map[string]engineProxy) {
	t.Helper()
	restore := setTestProxies(proxies)
	t.Cleanup(func() {
		restore()
		for deadline := time.Now().Add(5 * time.Second); heldDelaySlots() > 0; time.Sleep(10 * time.Millisecond) {
			if time.Now().After(deadline) {
				t.Error("member probes still hold delay test slots")
				return
			}
		}
	})
}

func stubRuntimeNodes(t *testing.T, nodes ...backend.NodeSnapshot) {
	t.Helper()
	previous := runtimeNodes
	runtimeNodes = func() []backend.NodeSnapshot { return nodes }
	t.Cleanup(func() { runtimeNodes = previous })
}

func delayOf(t *testing.T, name, url string, timeout int64) *Delay {
	t.Helper()
	done := make(chan *Delay, 1)
	go func() {
		done <- testDelayNow(TestDelayParams{ProxyName: name, TestUrl: url, Timeout: timeout})
	}()
	select {
	case result := <-done:
		return result
	case <-time.After(10 * time.Second):
		t.Fatal("delay test did not answer")
		return nil
	}
}

func testDelayNow(params TestDelayParams) *Delay {
	raw, _ := json.Marshal(params)
	answer := make(chan string, 1)
	handleAsyncTestDelay(string(raw), func(value string) { answer <- value })
	value := <-answer
	if value == "" {
		return nil
	}
	var delay Delay
	if json.Unmarshal([]byte(value), &delay) != nil {
		return nil
	}
	return &delay
}

func heldDelaySlots() int {
	held := 0
	for testDelaySem.TryAcquire(1) {
		held++
	}
	if held > 0 {
		testDelaySem.Release(int64(held))
	}
	return 50 - held
}

func TestABalancerAnswersWhileTheMemberItWouldPickIsDown(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(noContentAfterAMillisecond))
	defer server.Close()
	balance := balanceOver(t, "Balance", laggingProxy("down", time.Hour), namedProxy("up"))
	testBalancer(t, map[string]engineProxy{"Balance": balance})

	start := time.Now()
	delay := delayOf(t, "Balance", server.URL, 2000)

	if delay == nil || delay.Value <= 0 {
		t.Fatalf("delay = %+v, want the live member's", delay)
	}
	if elapsed := time.Since(start); elapsed > time.Second {
		t.Errorf("answered after %v, want it not waiting out the member that is down", elapsed)
	}
}

func TestABalancerAnswerLeavesItsSlowerMembersAlive(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(noContentAfterAMillisecond))
	defer server.Close()
	dialing := make(chan struct{})
	slow := gatedProxy("slow", func(ctx context.Context) error {
		close(dialing)
		return lagging(200 * time.Millisecond)(ctx)
	})
	fast := gatedProxy("fast", func(context.Context) error {
		<-dialing
		return nil
	})
	balance := balanceOver(t, "Balance", fast, slow)
	testBalancer(t, map[string]engineProxy{"Balance": balance})

	if delay := delayOf(t, "Balance", server.URL, 3000); delay == nil || delay.Value <= 0 {
		t.Fatalf("delay = %+v, want the fast member's", delay)
	}

	for wait := time.Now().Add(2 * time.Second); len(slow.DelayHistory()) == 0; {
		if time.Now().After(wait) {
			t.Fatal("the slower member never finished its test")
		}
		time.Sleep(10 * time.Millisecond)
	}
	if !slow.AliveForTestUrl(server.URL) {
		t.Error("the slower member was recorded as dead once the balancer had its answer")
	}
}

func TestABalancerWithEveryMemberDownTimesOut(t *testing.T) {
	balance := balanceOver(t, "Balance", laggingProxy("a", time.Hour), laggingProxy("b", time.Hour))
	testBalancer(t, map[string]engineProxy{"Balance": balance})

	delay := delayOf(t, "Balance", "http://127.0.0.1:1", 200)

	if delay == nil || delay.Value != delayTimedOut {
		t.Errorf("delay = %+v, want value %d", delay, delayTimedOut)
	}
}

func TestABalancerBehindASelectorAnswersWhileOneOfItsMembersIsDown(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(noContentAfterAMillisecond))
	defer server.Close()
	inner := balanceOver(t, "Inner", laggingProxy("down", time.Hour), namedProxy("up"))
	pick := selectorOver(t, "Pick", inner)
	balance := balanceOver(t, "Balance", pick)
	testBalancer(t, map[string]engineProxy{"Balance": balance, "Pick": pick})

	delay := delayOf(t, "Balance", server.URL, 2000)

	if delay == nil || delay.Value <= 0 {
		t.Errorf("delay = %+v, want the live member's under the selector's pick", delay)
	}
}

func TestABalancerMemberProbesEachTakeADelayTestSlot(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(noContentAfterAMillisecond))
	defer server.Close()
	entered := make(chan struct{}, 2)
	release := make(chan struct{})
	hold := func(ctx context.Context) error {
		entered <- struct{}{}
		select {
		case <-release:
			return nil
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	balance := balanceOver(t, "Balance", gatedProxy("a", hold), gatedProxy("b", hold))
	testBalancer(t, map[string]engineProxy{"Balance": balance})

	done := make(chan *Delay, 1)
	go func() {
		done <- testDelayNow(TestDelayParams{ProxyName: "Balance", TestUrl: server.URL, Timeout: 2000})
	}()
	for range 2 {
		select {
		case <-entered:
		case <-time.After(time.Second):
			t.Fatal("both members never started probing")
		}
	}
	if held := heldDelaySlots(); held != 2 {
		t.Errorf("slots held while both members probe = %d, want 2", held)
	}
	close(release)
	<-done
}

func TestABalancerLatticeProbesEachNodeOnce(t *testing.T) {
	probes := map[string]*atomic.Int32{}
	down := func(name string) *testProxy {
		probes[name] = &atomic.Int32{}
		return gatedProxy(name, func(context.Context) error {
			probes[name].Add(1)
			return errors.New("down")
		})
	}
	a, b := down("a"), down("b")
	shared := balanceOver(t, "Shared", a, b)
	balance := balanceOver(t, "Balance", balanceOver(t, "Left", shared, a), balanceOver(t, "Right", shared, b), selectorOver(t, "Pick", shared))
	testBalancer(t, map[string]engineProxy{"Balance": balance})

	if delay := delayOf(t, "Balance", "http://127.0.0.1:1", 2000); delay == nil || delay.Value != delayFailed {
		t.Fatalf("delay = %+v, want value %d", delay, delayFailed)
	}
	for name, count := range probes {
		if got := count.Load(); got != 1 {
			t.Errorf("%s probed %d times, want once however many groups reach it", name, got)
		}
	}
}

func TestABalancerAnswersWhenAMemberProbePanics(t *testing.T) {
	balance := balanceOver(t, "Balance",
		gatedProxy("panics", func(context.Context) error { panic("probe") }),
		gatedProxy("fails", func(context.Context) error { return errors.New("down") }),
	)
	testBalancer(t, map[string]engineProxy{"Balance": balance})

	done := make(chan *Delay, 1)
	go func() {
		done <- testDelayNow(TestDelayParams{ProxyName: "Balance", TestUrl: "http://127.0.0.1:1", Timeout: 2000})
	}()
	select {
	case delay := <-done:
		if delay != nil {
			t.Errorf("delay = %+v, want no verdict while a member's probe never finished", delay)
		}
	case <-time.After(time.Second):
		t.Fatal("the balancer kept waiting on the member whose probe panicked")
	}
}

func TestABalancerSkipsAnExternalNodeThatIsAsleep(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(noContentAfterAMillisecond))
	defer server.Close()
	probed := &atomic.Int32{}
	asleep := gatedProxy("napping", func(context.Context) error {
		probed.Add(1)
		return errors.New("no listener while asleep")
	})
	balance := balanceOver(t, "Balance", asleep, namedProxy("up"))
	testBalancer(t, map[string]engineProxy{"Balance": balance})
	stubRuntimeNodes(t, backend.NodeSnapshot{Name: "napping", State: "sleeping"})

	if delay := delayOf(t, "Balance", server.URL, 2000); delay == nil || delay.Value <= 0 {
		t.Fatalf("delay = %+v, want the awake member's", delay)
	}
	if got := probed.Load(); got != 0 {
		t.Errorf("the sleeping node was probed %d times", got)
	}
}

func TestABalancerWithOnlySleepingMembersNeverGetsASlot(t *testing.T) {
	balance := balanceOver(t, "Balance", namedProxy("a"), namedProxy("b"))
	testBalancer(t, map[string]engineProxy{"Balance": balance})
	stubRuntimeNodes(t,
		backend.NodeSnapshot{Name: "a", Awake: false},
		backend.NodeSnapshot{Name: "b", Awake: false},
	)

	if delay := delayOf(t, "Balance", "https://example.org", 2000); delay != nil {
		t.Errorf("delay = %+v, want no verdict", delay)
	}
}
