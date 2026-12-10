package backend

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"
)

type smartByeDPIHost struct {
	*nodeHost
	directResults   map[string]bool
	strategyResults map[string]map[string]bool
	attemptNeeded   map[string]int
	attemptCounts   map[string]int
	probedOrder     []string
	stopErrors      map[string]error
	probeBlock      map[string]bool
	probeStarted    chan struct{}
	preResolved     int
	recentStrategy  string
	scope           string
}

func newSmartByeDPIHost() *smartByeDPIHost {
	h := &smartByeDPIHost{
		nodeHost:        newNodeHost(),
		directResults:   map[string]bool{},
		strategyResults: map[string]map[string]bool{},
		attemptNeeded:   map[string]int{},
		attemptCounts:   map[string]int{},
		stopErrors:      map[string]error{},
		probeBlock:      map[string]bool{},
	}
	h.graph = RoutingGraph{
		Mode:  "rule",
		Roots: []string{"Auto"},
		Groups: map[string]RoutingGroup{
			"Auto": {
				Type:    "fallback",
				Members: []string{"Bye", "DIRECT"},
				Now:     "DIRECT",
				TestURL: "https://example.com/204",
				Alive:   map[string]bool{"Bye": false, "DIRECT": true},
			},
		},
		DialerProxies: map[string]string{},
	}
	return h
}

func (h *smartByeDPIHost) PreResolve(ctx context.Context, urls []string, resolvers []string) {
	h.mu.Lock()
	h.preResolved++
	h.mu.Unlock()
}

func (h *smartByeDPIHost) ProbeDirect(ctx context.Context, probe NodeProbe) (bool, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.directResults[probe.URL], ctx.Err()
}

func (h *smartByeDPIHost) NetworkScope(ctx context.Context) (string, error) {
	h.mu.Lock()
	scope := h.scope
	h.mu.Unlock()
	if scope == "" {
		scope = "network-a"
	}
	return scope, ctx.Err()
}

func (h *smartByeDPIHost) Probe(ctx context.Context, probe NodeProbe) (bool, error) {
	h.mu.Lock()
	h.probes++
	h.lastProbe = probe
	var found *NodeLaunch
	for _, launch := range h.processes {
		if launch.Node.Port == probe.Port {
			cp := launch
			found = &cp
			break
		}
	}
	if found == nil {
		h.mu.Unlock()
		return false, nil
	}
	strat := found.Strategy
	h.probedOrder = append(h.probedOrder, strat)
	if h.probeBlock[strat] {
		started := h.probeStarted
		h.mu.Unlock()
		if started != nil {
			select {
			case started <- struct{}{}:
			default:
			}
		}
		<-ctx.Done()
		return false, ctx.Err()
	}
	defer h.mu.Unlock()
	key := strat + "|" + probe.URL
	h.attemptCounts[key]++
	if need := h.attemptNeeded[strat]; need > 1 && h.attemptCounts[key] < need {
		return false, ctx.Err()
	}
	if perURL, ok := h.strategyResults[strat]; ok {
		return perURL[probe.URL], ctx.Err()
	}
	return strat == h.goodStrategy, ctx.Err()
}

func (h *smartByeDPIHost) Stop(ctx context.Context, id string) error {
	h.mu.Lock()
	var stopErr error
	if launch, ok := h.processes[id]; ok && launch.Probe {
		stopErr = h.stopErrors[launch.Strategy]
	}
	delete(h.processes, id)
	h.mu.Unlock()
	return stopErr
}

func (h *smartByeDPIHost) RecentVerified(ctx context.Context, id, fingerprint, excludeScope string, revision int) (string, error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.recentStrategy, ctx.Err()
}

func makeByeDPINode(options autoOptions) NodePlan {
	if options.Mode == "" {
		options.Mode = "auto"
	}
	if options.Test.Timeout == 0 {
		options.Test.Timeout = 1
	}
	if options.Test.Concurrency == 0 {
		options.Test.Concurrency = 4
	}
	if options.Test.Ratio == 0 {
		options.Test.Ratio = 1
	}
	if options.Selection.Concurrency == 0 {
		options.Selection.Concurrency = 2
	}
	options.Selection.Background = true
	if options.Cache.TTL == 0 {
		options.Cache.TTL = 7 * 86400
	}
	if options.Cache.Recheck == 0 {
		options.Cache.Recheck = 86400
	}
	if options.Cache.Failures == 0 {
		options.Cache.Failures = 2
	}
	if options.Cache.Retry == 0 {
		options.Cache.Retry = 300
	}
	raw, _ := json.Marshal(options)
	node := NodePlan{
		ID:       "byedpi-" + strings.Repeat("e", 32),
		Name:     "Bye",
		Type:     "byedpi",
		Host:     "127.0.0.1",
		Port:     35600,
		Files:    map[string]string{},
		Metadata: map[string]string{"service-auth-user": "u", "service-auth-password": "p"},
	}
	node.Files["built-in-proxies/byedpi/"+node.ID+"/config.json"] = string(raw)
	return node
}

func openSmartByeDPI(t *testing.T, mechanism *smartByeDPIHost) (*Backend, *strategyDiagnosticEngine) {
	t.Helper()
	h := newHost()
	engine := &strategyDiagnosticEngine{hostEngine: hostEngine{h}}
	b, err := Open(newStore(t), h, engine, nil, hostPlatform{h}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = b.Close() })
	return b, engine
}

func TestByeDPIDirectBaselineKeepsFallbackWithoutScanning(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	urls := []string{"https://a.example/", "https://b.example/"}
	mechanism.directResults[urls[0]] = true
	mechanism.directResults[urls[1]] = true
	mechanism.strategyResults["-fallback"] = map[string]bool{urls[0]: true, urls[1]: true}

	b, _ := openSmartByeDPI(t, mechanism)
	node := makeByeDPINode(autoOptions{
		Strategies: []string{"-s1", "-s2", "-s3"},
		Fallback:   "-fallback",
	})
	// Set URLs inside config.
	var opt autoOptions
	_ = json.Unmarshal([]byte(node.Files["built-in-proxies/byedpi/"+node.ID+"/config.json"]), &opt)
	opt.Test.URLs = urls
	raw, _ := json.Marshal(opt)
	node.Files["built-in-proxies/byedpi/"+node.ID+"/config.json"] = string(raw)

	run(t, b, "connect", "connect", nodeInput(node))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	launch := mechanism.processes[node.ID]
	cached := mechanism.caches[node.ID+"network-a"]
	starts := mechanism.starts
	probed := append([]string(nil), mechanism.probedOrder...)
	mechanism.mu.Unlock()

	if launch.Strategy != "-fallback" || !cached.Verified || cached.Partial {
		t.Fatalf("expected verified fallback without scan: strategy=%q cache=%+v", launch.Strategy, cached)
	}
	for _, p := range probed {
		if p != "-fallback" {
			t.Fatalf("direct baseline should not have scanned %q (probed=%v)", p, probed)
		}
	}
	// Initial start of ByeDPI + 1 probe of fallback (no restart of main node).
	if starts != 2 {
		t.Fatalf("expected 1 main start + 1 fallback probe start, got %d", starts)
	}
}

func TestByeDPISmartPartialSelectionAndShortRecheck(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	uOpen := "https://open.example/"
	uBlocked1 := "https://blocked1.example/"
	uBlocked2 := "https://blocked2.example/"
	uDead := "https://dead-ip.example/"
	urls := []string{uOpen, uBlocked1, uBlocked2, uDead}

	mechanism.directResults[uOpen] = true
	mechanism.directResults[uBlocked1] = false
	mechanism.directResults[uBlocked2] = false
	mechanism.directResults[uDead] = false

	// -useless only opens already-open site -> MUST NOT be picked.
	mechanism.strategyResults["-useless"] = map[string]bool{uOpen: true}
	// -breaks-open opens both blocked sites, but breaks uOpen -> MUST NOT be picked.
	mechanism.strategyResults["-breaks-open"] = map[string]bool{uOpen: false, uBlocked1: true, uBlocked2: true}
	// -partial-one opens 1 blocked + uOpen.
	mechanism.strategyResults["-partial-one"] = map[string]bool{uOpen: true, uBlocked1: true}
	// -partial-best opens 2 blocked + uOpen (best valid partial!).
	mechanism.strategyResults["-partial-best"] = map[string]bool{uOpen: true, uBlocked1: true, uBlocked2: true}

	b, _ := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-useless", "-breaks-open", "-partial-one", "-partial-best"},
		Fallback:   "-useless",
	}
	opt.Test.URLs = urls
	opt.Selection.Concurrency = 2
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	for range 5 {
		if err := b.ReconcileNodes(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	mechanism.mu.Lock()
	launch := mechanism.processes[node.ID]
	cached := mechanism.caches[node.ID+"network-a"]
	refreshed := len(mechanism.refreshedGroups)
	probedProxies := len(mechanism.proxyProbeCalls)
	mechanism.mu.Unlock()

	if launch.Strategy != "-partial-best" || !cached.Verified || !cached.Partial {
		t.Fatalf("expected best partial strategy -partial-best: launch=%q cache=%+v", launch.Strategy, cached)
	}
	if refreshed == 0 || probedProxies == 0 {
		t.Fatalf("expected mihomo group refresh after strategy switch: refreshed=%d proxyProbes=%d", refreshed, probedProxies)
	}

	// After 2 hours (partial recheck TTL), the dead site recovers and background
	// selection upgrades to a full 100% strategy automatically.
	mechanism.mu.Lock()
	mechanism.strategyResults["-partial-best"][uDead] = true
	mechanism.mu.Unlock()
	mechanism.advance(2*time.Hour + time.Minute)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	upgraded := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if !upgraded.Verified || upgraded.Partial || upgraded.Strategy != "-partial-best" {
		t.Fatalf("partial strategy did not upgrade to full verified after 2h: %+v", upgraded)
	}
}

func TestByeDPIAutoFlagRetriesAndRecentNeighborAndCleanupResilience(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	u := "https://yt.example/"
	mechanism.directResults[u] = false
	// Strategy with -At,r,s,c fails on attempts 1 and 2, succeeds on attempt 3!
	autoStrat := "-o1 -At,r,s,c -f-1 -At,r,s,c -d1"
	mechanism.strategyResults[autoStrat] = map[string]bool{u: true}
	mechanism.attemptNeeded[autoStrat] = 3
	// Sibling strategy returns cleanup Stop error — must NOT discard winning autoStrat!
	mechanism.stopErrors["-bad"] = errors.New("simulated probe cleanup error")
	// Provide autoStrat via RecentVerified from another scope so it's tried right away.
	mechanism.recentStrategy = autoStrat

	b, engine := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-bad", "-other", autoStrat},
		Fallback:   "-bad",
	}
	opt.Test.URLs = []string{u}
	opt.Selection.Concurrency = 2
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	launch := mechanism.processes[node.ID]
	cached := mechanism.caches[node.ID+"network-a"]
	attempts := mechanism.attemptCounts[autoStrat+"|"+u]
	mechanism.mu.Unlock()

	if launch.Strategy != autoStrat || !cached.Verified {
		t.Fatalf("auto-switching strategy was not selected despite cleanup error: launch=%q cache=%+v", launch.Strategy, cached)
	}
	if attempts != 3 {
		t.Fatalf("expected 3 attempts for multi--A strategy, got %d", attempts)
	}
	engine.mu.Lock()
	hasCleanupDiag := false
	for _, op := range engine.failures {
		if op == "node.strategy.cleanup" {
			hasCleanupDiag = true
		}
	}
	engine.mu.Unlock()
	if !hasCleanupDiag {
		t.Fatal("expected cleanup error to be recorded via RuntimeDiagnostics without discarding winner")
	}
}

func TestByeDPIBackgroundRecheckConfirmAndReactiveMihomoTrigger(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	u := "https://yt.example/"
	mechanism.directResults[u] = false
	mechanism.strategyResults["-s1"] = map[string]bool{u: true}
	mechanism.strategyResults["-s2"] = map[string]bool{u: true}

	b, _ := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-s1", "-s2"},
		Fallback:   "-s1",
	}
	opt.Test.URLs = []string{u}
	opt.Selection.Concurrency = 1
	opt.Cache.Recheck = 3600
	opt.Cache.Failures = 2
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	// Confirm fallback -s1 in place.
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	// Mark light node as running after 1s observation tick.
	mechanism.advance(time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}

	// Simulate provider breaking -s1 AND mihomo reporting Bye dead while network is up.
	mechanism.mu.Lock()
	mechanism.strategyResults["-s1"][u] = false
	g := mechanism.graph.Groups["Auto"]
	g.Alive["Bye"] = false
	mechanism.graph.Groups["Auto"] = g
	mechanism.mu.Unlock()

	// Advance past reactive grace window (2m) -> reactive trigger runs 1st failed recheck.
	mechanism.advance(3 * time.Minute)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	afterFirstFail := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if afterFirstFail.Failures != 1 {
		t.Fatalf("expected 1st reactive recheck failure, got %+v", afterFirstFail)
	}

	// Advance 90 seconds -> confirmation recheck fires automatically (2nd failure)
	// and switches to -s2 in background!
	mechanism.advance(recheckConfirmDelay)
	for range 3 {
		if err := b.ReconcileNodes(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	mechanism.mu.Lock()
	finalLaunch := mechanism.processes[node.ID]
	finalCache := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if finalLaunch.Strategy != "-s2" || !finalCache.Verified || finalCache.Failures != 0 {
		t.Fatalf("expected automatic failover to -s2 after confirmed recheck: launch=%q cache=%+v", finalLaunch.Strategy, finalCache)
	}
}

func TestByeDPIUnverifiedRetryBackoffWithoutRestart(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	u := "https://yt.example/"
	mechanism.directResults[u] = false

	b, _ := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-s1"},
		Fallback:   "-s1",
	}
	opt.Test.URLs = []string{u}
	opt.Cache.Retry = 300
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	c1 := mechanism.caches[node.ID+"network-a"]
	probesAfterFirst := mechanism.probes
	mechanism.mu.Unlock()
	if c1.Verified || c1.Failures != 1 {
		t.Fatalf("expected unverified failure #1, got %+v", c1)
	}

	// Before 5m retry expires -> no retry probes.
	mechanism.advance(4 * time.Minute)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	probesBeforeFirstRetry := mechanism.probes
	mechanism.mu.Unlock()
	if probesBeforeFirstRetry != probesAfterFirst {
		t.Fatal("retried before backoff elapsed")
	}

	// At 5m -> 2nd failed scan schedules 15m backoff (3x).
	mechanism.advance(time.Minute)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	c2 := mechanism.caches[node.ID+"network-a"]
	probesAfterSecond := mechanism.probes
	mechanism.mu.Unlock()
	if c2.Failures != 2 || probesAfterSecond == probesAfterFirst {
		t.Fatalf("expected 2nd retry at 5m: cache=%+v probes=%d->%d", c2, probesAfterFirst, probesAfterSecond)
	}

	// At +10m (only 10m of 15m backoff) -> still waiting; then network fixes -s1 at +15m!
	mechanism.advance(10 * time.Minute)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	probesBeforeSecondRetry := mechanism.probes
	mechanism.strategyResults["-s1"] = map[string]bool{u: true}
	mechanism.mu.Unlock()
	if probesBeforeSecondRetry != probesAfterSecond {
		t.Fatal("retried before 15m second backoff elapsed")
	}

	mechanism.advance(5 * time.Minute)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	recovered := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if !recovered.Verified || recovered.Failures != 0 {
		t.Fatalf("expected recovery after 15m retry backoff, got %+v", recovered)
	}
}

func TestByeDPIBatchTimeoutCoversMultiWaveAutoStrategies(t *testing.T) {
	var opt autoOptions
	opt.Test.Timeout = 5
	opt.Test.Concurrency = 16
	opt.Test.URLs = make([]string, 32)
	for i := range opt.Test.URLs {
		opt.Test.URLs[i] = "https://example.com/"
	}
	plain := opt.batchTimeout([]string{"-d1"})
	if plain != 10*time.Second {
		t.Fatalf("plain 2-wave timeout = %v, want 10s", plain)
	}
	multiAuto := opt.batchTimeout([]string{"-n google.com -As -d1 -As -o2 -As -r5"})
	if multiAuto < 18*time.Second {
		t.Fatalf("multi--A 2-wave timeout = %v, want >= 18s for 2 waves x 3 attempts x 3s", multiAuto)
	}
	opt.Test.URLs = make([]string, 64)
	for i := range opt.Test.URLs {
		opt.Test.URLs[i] = "https://example.com/"
	}
	fourWaves := opt.batchTimeout([]string{"-n google.com -As -d1 -As -o2 -As -r5"})
	if fourWaves < 36*time.Second {
		t.Fatalf("multi--A 4-wave timeout = %v, want >= 36s for 4 waves x 3 attempts x 3s", fourWaves)
	}
}

func TestByeDPIRecheckFailureResetsScanBackoffAndPreservesConfirmDelayOnReconnect(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	u := "https://yt.example/"
	mechanism.directResults[u] = false
	mechanism.strategyResults["-s1"] = map[string]bool{u: true}

	b, _ := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-s1", "-s2"},
		Fallback:   "-s1",
	}
	opt.Test.URLs = []string{u}
	opt.Selection.Concurrency = 1
	opt.Cache.Recheck = 3600
	opt.Cache.Failures = 2
	opt.Cache.Retry = 300
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}

	// Break -s1 and trigger scheduled recheck #1 -> Failures=1, LastFailureAt set.
	mechanism.mu.Lock()
	mechanism.strategyResults["-s1"][u] = false
	mechanism.mu.Unlock()
	mechanism.advance(time.Hour + time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	afterFail1 := mechanism.caches[node.ID+"network-a"]
	probesAfterFail1 := mechanism.probes
	mechanism.mu.Unlock()
	if afterFail1.Failures != 1 || afterFail1.LastFailureAt.IsZero() {
		t.Fatalf("expected failure #1 with LastFailureAt, got %+v", afterFail1)
	}

	// Reconnect 10 seconds later: must NOT immediately trigger confirmation recheck.
	mechanism.advance(10 * time.Second)
	run(t, b, "stop1", "stop", "")
	run(t, b, "reconnect", "connect", nodeInput(node))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	probesRightAfterReconnect := mechanism.probes
	mechanism.mu.Unlock()
	if probesRightAfterReconnect != probesAfterFail1 {
		t.Fatalf("confirmation recheck fired early after reconnect: probes %d -> %d", probesAfterFail1, probesRightAfterReconnect)
	}

	// After remaining 80s (total 90s), confirmation recheck fails (#2) and full scan fails ->
	// backoff must start at Failures=1 (5m), NOT 3 (1h).
	mechanism.advance(80 * time.Second)
	for range 4 {
		if err := b.ReconcileNodes(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	mechanism.mu.Lock()
	afterFullFail := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if afterFullFail.Verified || afterFullFail.Failures != 1 {
		t.Fatalf("expected first failed scan after recheck to start at Failures=1 (5m), got %+v", afterFullFail)
	}

	// Reconnect after 5m retry expires -> second failed scan must advance to Failures=2 (15m).
	mechanism.advance(5*time.Minute + time.Second)
	run(t, b, "stop2", "stop", "")
	run(t, b, "reconnect2", "connect", nodeInput(node))
	for range 4 {
		if err := b.ReconcileNodes(context.Background()); err != nil {
			t.Fatal(err)
		}
	}
	mechanism.mu.Lock()
	afterReconnectFail := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if afterReconnectFail.Verified || afterReconnectFail.Failures != 2 {
		t.Fatalf("expected reconnect scan failure to preserve backoff progression to Failures=2, got %+v", afterReconnectFail)
	}
}

func TestByeDPIWinnerOwnStopErrorRejectedAndRecheckRecoveryNotifiesMihomo(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	u := "https://yt.example/"
	mechanism.directResults[u] = false
	mechanism.strategyResults["-s1"] = map[string]bool{u: true}
	mechanism.stopErrors["-s1"] = errors.New("winner stop failed")

	b, _ := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-s1"},
		Fallback:   "-s1",
	}
	opt.Test.URLs = []string{u}
	opt.Selection.Concurrency = 1
	opt.Cache.Recheck = 3600
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	unverified := mechanism.caches[node.ID+"network-a"]
	delete(mechanism.stopErrors, "-s1")
	mechanism.mu.Unlock()
	if unverified.Verified {
		t.Fatalf("winner with own Stop error must not be cached as verified: %+v", unverified)
	}

	// Retry after transient 30s selection backoff succeeds and notifies mihomo even without switching strategy.
	mechanism.advance(31 * time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	verified := mechanism.caches[node.ID+"network-a"]
	probesAfterVerify := len(mechanism.proxyProbeCalls)
	mechanism.mu.Unlock()
	if !verified.Verified || probesAfterVerify == 0 {
		t.Fatalf("expected verified fallback to notify mihomo: cache=%+v proxyProbes=%d", verified, probesAfterVerify)
	}

	// Trigger scheduled recheck pass -> must also notify mihomo so dead groups recover.
	mechanism.advance(time.Hour + time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	probesAfterRecheck := len(mechanism.proxyProbeCalls)
	mechanism.mu.Unlock()
	if probesAfterRecheck <= probesAfterVerify {
		t.Fatalf("expected successful recheck to notify mihomo: before=%d after=%d", probesAfterVerify, probesAfterRecheck)
	}
}

func TestByeDPIProbeBatchPropagatesStopErrorOnTimeoutAndPreservesCooldownWithinSameScope(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	u := "https://yt.example/"
	mechanism.directResults[u] = true
	stopErr := errors.New("probe stop failed after timeout")
	mechanism.stopErrors["-fallback"] = stopErr

	mechanism.probeBlock["-fallback"] = true

	b, _ := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-fallback"},
		Fallback:   "-fallback",
	}
	opt.Test.URLs = []string{u}
	opt.Selection.Concurrency = 1
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	c := b.coordinator
	n := c.nodes[node.ID]

	// Batch context expires during Probe AND Stop returns an error:
	// probeBatch must return the Stop error rather than masking it with DeadlineExceeded.
	batchCtx, cancel := context.WithTimeout(context.Background(), 50*time.Millisecond)
	defer cancel()
	_, _, _, err := c.probeBatch(batchCtx, n, []string{"-fallback"})
	if !errors.Is(err, stopErr) {
		t.Fatalf("expected Stop error to take precedence over batch timeout, got %v", err)
	}

	// Stop returning context.DeadlineExceeded itself must NOT be treated as a probe batch timeout
	// by ensureDirectBaseline (must return error and leave fallback untested).
	mechanism.mu.Lock()
	delete(mechanism.probeBlock, "-fallback")
	mechanism.stopErrors["-fallback"] = context.DeadlineExceeded
	mechanism.mu.Unlock()
	n.resetSelectionRun()
	if _, err := c.ensureDirectBaseline(context.Background(), n); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("expected cleanup DeadlineExceeded to propagate from ensureDirectBaseline, got %v", err)
	}
	if n.testedStrategies["-fallback"] {
		t.Fatal("fallback was marked tested despite Stop returning DeadlineExceeded")
	}
	mechanism.mu.Lock()
	delete(mechanism.stopErrors, "-fallback")
	mechanism.mu.Unlock()

	// Same-scope selectForeground preserves lastReactiveRecheckAt; different scope resets it.
	stamp := mechanism.now()
	n.scope = "network-a"
	n.lastReactiveRecheckAt = stamp
	mechanism.mu.Lock()
	mechanism.scope = "network-a"
	mechanism.mu.Unlock()
	if err := c.selectForeground(context.Background(), n); err != nil {
		t.Fatal(err)
	}
	if !n.lastReactiveRecheckAt.Equal(stamp) {
		t.Fatalf("same-scope selectForeground reset reactive cooldown: got %v, want %v", n.lastReactiveRecheckAt, stamp)
	}

	mechanism.mu.Lock()
	mechanism.scope = "network-b"
	mechanism.mu.Unlock()
	if err := c.selectForeground(context.Background(), n); err != nil {
		t.Fatal(err)
	}
	if !n.lastReactiveRecheckAt.IsZero() {
		t.Fatalf("cross-scope selectForeground kept old reactive cooldown: %v", n.lastReactiveRecheckAt)
	}
}

type testStrategyPlatformEngine struct{ testDemandPlatformEngine }

func (testStrategyPlatformEngine) Command(context.Context, EngineCommand) error { return nil }

func TestByeDPINetworkEventPreemptsLongStrategyProbe(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	mechanism.probeStarted = make(chan struct{}, 1)
	u := "https://yt.example/"
	mechanism.directResults[u] = false
	mechanism.probeBlock["-slow"] = true

	h := newHost()
	b, err := Open(newStore(t), h, testStrategyPlatformEngine{testDemandPlatformEngine{hostEngine{h}}}, nil, hostPlatform{h}, NodeOptions{
		Adapter: mechanism, Inspection: mechanism, Cache: mechanism, ABI: "host", Now: mechanism.now, ManualTicks: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = b.Close() })

	opt := autoOptions{
		Strategies: []string{"-slow", "-fast"},
		Fallback:   "-slow",
	}
	opt.Test.URLs = []string{u}
	opt.Test.Timeout = 30
	opt.Selection.Concurrency = 1
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	// Establish initial network sequence so the subsequent network switch triggers node refresh.
	if err := b.runSystemCommand(context.Background(), "net-init", EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 1, Kind: "network", Scope: "network-a", NetworkHandle: 1, Available: true, Validated: true}),
	}); err != nil {
		t.Fatal(err)
	}

	reconcileDone := make(chan error, 1)
	go func() {
		reconcileDone <- b.ReconcileNodes(context.Background())
	}()

	select {
	case <-mechanism.probeStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("strategy probe did not start")
	}

	// Switch to network-b while the 30s probe is blocked; network event must preempt it promptly.
	mechanism.mu.Lock()
	mechanism.scope = "network-b"
	delete(mechanism.probeBlock, "-slow")
	mechanism.strategyResults["-fast"] = map[string]bool{u: true}
	mechanism.mu.Unlock()

	netCtx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	if err := b.runSystemCommand(netCtx, "net-switch", EngineCommand{
		Method: "platform.event",
		Params: mustMarshalEvent(PlatformEvent{Sequence: 2, Kind: "network", Scope: "network-b", NetworkHandle: 2, Available: true, Validated: true}),
	}); err != nil {
		t.Fatalf("network event blocked behind long strategy probe: %v", err)
	}
	select {
	case err := <-reconcileDone:
		if err != nil {
			t.Fatalf("preempted ReconcileNodes returned error: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("preempted ReconcileNodes did not finish promptly")
	}
	n := b.coordinator.nodes[node.ID]
	if n.scope != "network-b" || !n.pending || n.selectionFailures != 0 {
		t.Fatalf("expected clean reset for network-b after preemption: scope=%q pending=%v failures=%d", n.scope, n.pending, n.selectionFailures)
	}
}

func TestByeDPIReactiveRecheckRespectsScheduledConfirmDelay(t *testing.T) {
	mechanism := newSmartByeDPIHost()
	u := "https://yt.example/"
	mechanism.directResults[u] = false
	mechanism.strategyResults["-s1"] = map[string]bool{u: true}
	mechanism.strategyResults["-s2"] = map[string]bool{u: true}

	b, _ := openSmartByeDPI(t, mechanism)
	opt := autoOptions{
		Strategies: []string{"-s1", "-s2"},
		Fallback:   "-s1",
	}
	opt.Test.URLs = []string{u}
	opt.Selection.Concurrency = 1
	opt.Cache.Recheck = 3600
	opt.Cache.Failures = 2
	node := makeByeDPINode(opt)

	run(t, b, "connect", "connect", nodeInput(node))
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.advance(time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}

	// Scheduled recheck #1 fails -> LastFailureAt recorded, lastReactiveRecheckAt still zero.
	mechanism.mu.Lock()
	mechanism.strategyResults["-s1"][u] = false
	g := mechanism.graph.Groups["Auto"]
	g.Alive["Bye"] = false
	mechanism.graph.Groups["Auto"] = g
	mechanism.mu.Unlock()

	mechanism.advance(time.Hour + time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	afterScheduledFail := mechanism.caches[node.ID+"network-a"]
	probesAfterFail1 := mechanism.probes
	mechanism.mu.Unlock()
	if afterScheduledFail.Failures != 1 {
		t.Fatalf("expected scheduled failure #1, got %+v", afterScheduledFail)
	}

	// 10s later, mihomo still reports Bye dead: reactive branch must NOT bypass the 90s confirm delay.
	mechanism.advance(10 * time.Second)
	if err := b.ReconcileNodes(context.Background()); err != nil {
		t.Fatal(err)
	}
	mechanism.mu.Lock()
	probesDuringDelay := mechanism.probes
	cacheDuringDelay := mechanism.caches[node.ID+"network-a"]
	mechanism.mu.Unlock()
	if probesDuringDelay != probesAfterFail1 || cacheDuringDelay.Failures != 1 {
		t.Fatalf("reactive recheck bypassed 90s confirm delay: probes %d->%d cache=%+v", probesAfterFail1, probesDuringDelay, cacheDuringDelay)
	}
}
