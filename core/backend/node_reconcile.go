package backend

import (
	"context"
	"errors"
	"slices"
	"strings"
	"time"
)

func (c *runtimeCoordinator) signalNodeLoop() {
	c.mu.Lock()
	wake := c.nodeWake
	c.mu.Unlock()
	if wake != nil {
		select {
		case wake <- struct{}{}:
		default:
		}
	}
}

func (c *runtimeCoordinator) activateNodeLoop(epoch uint64) {
	if c.nodeOptions == nil || len(c.nodeOrder) == 0 {
		return
	}
	c.mu.Lock()
	if c.epoch != epoch || c.closed || c.document.Applied == nil || !c.document.Applied.Running || !c.document.Desired.Running || c.observed.State != "running" {
		c.mu.Unlock()
		return
	}
	if c.nodeCancel != nil {
		c.nodeCancel()
	}
	ctx, cancel := context.WithCancel(context.Background())
	wake := make(chan struct{}, 1)
	c.nodeCancel = cancel
	c.nodeContext = ctx
	c.nodeWake = wake
	manual := c.nodeOptions.ManualTicks
	if !manual {
		c.workers.Add(1)
	}
	c.mu.Unlock()
	c.nextDemandCheck = c.now()
	if manual {
		return
	}
	go func() {
		defer c.workers.Done()
		for {
			delay := c.nextNodeDelay()
			if err := c.waitNodeTick(ctx, wake, delay); err != nil {
				return
			}
			if err := (&Backend{c}).ReconcileNodes(ctx); err != nil && ctx.Err() != nil {
				return
			}
		}
	}()
}

func (c *runtimeCoordinator) waitNodeTick(ctx context.Context, wake <-chan struct{}, d time.Duration) error {
	if d <= 0 {
		select {
		case <-ctx.Done():
			return ctx.Err()
		default:
			return nil
		}
	}
	if c.nodeOptions != nil && c.nodeOptions.Wait != nil {
		return c.nodeOptions.Wait(ctx, d)
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-wake:
		return nil
	case <-timer.C:
		return nil
	}
}

// ReconcileNodes is driven by the backend timer or the host's OS-event queue.
// It does not accept a plan or runtime state from an attached UI.
func (b *Backend) ReconcileNodes(ctx context.Context) error {
	c := b.coordinator
	c.commands.Lock()
	defer c.commands.Unlock()
	c.mu.Lock()
	generation := c.epoch
	lifetime := c.nodeContext
	allowed := !c.closed && c.nodeOptions != nil && c.document.Applied != nil && c.document.Applied.Running && c.document.Desired.Running && c.active == nil
	c.mu.Unlock()
	if !allowed || lifetime == nil {
		return nil
	}
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	detach := context.AfterFunc(lifetime, cancel)
	defer detach()
	if err := ctx.Err(); err != nil {
		return err
	}
	now := c.now()
	var reactiveGraph RoutingGraph
	reactiveGraphLoaded := false
	reactiveHasNetwork := false
	for _, id := range c.nodeOrder {
		node := c.nodes[id]
		if node.awake {
			if err := c.observeNode(ctx, node, generation); err != nil && ctx.Err() != nil {
				return ctx.Err()
			}
		}
		if node.awake && node.auto != nil && !node.pending {
			if !node.nextSelectionAt.IsZero() && !now.Before(node.nextSelectionAt) {
				node.nextSelectionAt = time.Time{}
				if node.cache.Verified && !node.cache.Partial && now.Sub(node.cache.CheckedAt) <= node.auto.cacheTTL(false) {
					node.recheck = true
					node.pending = true
				} else {
					node.recheck = false
					node.pending = true
					node.nextStrategy = 0
					node.resetSelectionRun()
					c.preparePriorityCandidates(ctx, node, node.cache.Fingerprint, node.scope, "")
				}
			} else if node.observed == "running" && node.cache.Verified && !node.recheck &&
				(node.cache.LastFailureAt.IsZero() || now.Sub(node.cache.LastFailureAt) >= recheckConfirmDelay) &&
				now.Sub(node.cache.CheckedAt) >= reactiveRecheckGrace &&
				(node.lastReactiveRecheckAt.IsZero() || now.Sub(node.lastReactiveRecheckAt) >= reactiveRecheckCooldown) &&
				c.nodeOptions.Inspection != nil {
				if !reactiveGraphLoaded {
					reactiveGraphLoaded = true
					if hasNet, netErr := c.nodeOptions.Inspection.HasNetwork(ctx); netErr == nil && hasNet {
						if g, gErr := c.nodeOptions.Inspection.RoutingGraph(ctx); gErr == nil {
							reactiveGraph = g
							reactiveHasNetwork = true
						}
					}
					if ctx.Err() != nil {
						return ctx.Err()
					}
				}
				if reactiveHasNetwork && nodeDeadInRoutingGraph(reactiveGraph, node.plan.Name) {
					node.lastReactiveRecheckAt = now
					node.nextSelectionAt = time.Time{}
					node.recheck = true
					node.pending = true
				}
			}
		}
		if node.pending {
			var preempted bool
			if err := c.nodeOperation(ctx, node.plan.ID, "node.strategy", func(operation context.Context) error {
				err := c.continueSelection(operation, node, generation)
				preempted = operation.Err() != nil && ctx.Err() == nil
				return err
			}); err != nil {
				if ctx.Err() != nil {
					return ctx.Err()
				}
				if preempted || errors.Is(err, ErrSuperseded) {
					// Yield c.commands immediately to a waiting network event
					// without penalizing strategy selection with failure backoff.
					return nil
				}
				// Back off after a transient selection error instead of
				// permanently disabling background strategy selection.
				node.selectionFailures++
				node.pending = false
				node.nextSelectionAt = c.now().Add(strategyRetryBackoff(node.selectionFailures, 30*time.Second))
			}
		}
	}
	if c.hasHeavyNodes() && !c.now().Before(c.nextDemandCheck) {
		c.nextDemandCheck = c.now().Add(heavyDemandCheckInterval)
		if err := c.reconcileDemand(ctx, generation); err != nil && ctx.Err() != nil {
			return ctx.Err()
		}
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	c.publishNodes(generation)
	return nil
}

func (c *runtimeCoordinator) reconcileDemand(ctx context.Context, generation uint64) error {
	if c.nodeOptions == nil || c.nodeOptions.Inspection == nil {
		return nil
	}
	graph, err := c.nodeOptions.Inspection.RoutingGraph(ctx)
	if err != nil {
		return err
	}
	hasNetwork, netErr := c.nodeOptions.Inspection.HasNetwork(ctx)
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if netErr != nil {
		hasNetwork = false
	}

	now := c.now()
	heavy := map[string]HeavyNodeState{}
	for _, id := range c.nodeOrder {
		n := c.nodes[id]
		if !isDemandManaged(n.plan) {
			continue
		}
		heavy[n.plan.Name] = HeavyNodeState{
			Awake:     n.awake,
			Running:   n.awake && n.observed == "running",
			Starting:  n.awake && n.observed == "starting",
			InBackoff: now.Before(n.retryUntil),
		}
	}
	c.pruneFailedFallbackPins(graph, heavy)
	demands := ComputeNodeDemand(graph, c.nodeSelected, heavy, hasNetwork)

	var chains [][]string
	chainsLoaded := false
	chainsErr := false
	loadChains := func() ([][]string, bool) {
		if !chainsLoaded {
			chainsLoaded = true
			var err error
			chains, err = c.nodeOptions.Inspection.Connections(ctx)
			if err != nil {
				chainsErr = true
			}
		}
		return chains, !chainsErr
	}

	for _, id := range c.nodeOrder {
		node := c.nodes[id]
		if !isDemandManaged(node.plan) {
			continue
		}
		d := demands[node.plan.Name]
		if d.Needed {
			node.timeIdle = time.Time{}
			if node.awake {
				if node.observed == "starting" {
					node.pendingExplicit = node.pendingExplicit || d.Explicit
					for _, p := range d.Probes {
						if !slices.Contains(node.pendingProbes, p) {
							node.pendingProbes = append(node.pendingProbes, p)
						}
					}
					if len(d.Pins) > 0 {
						if node.pendingPins == nil {
							node.pendingPins = map[string]string{}
						}
						for g, target := range d.Pins {
							node.pendingPins[g] = target
						}
					}
				}
				continue
			}
			if now.Before(node.retryUntil) {
				continue
			}
			if !d.Explicit && !hasNetwork {
				continue
			}
			if err := c.wakeHeavyNode(ctx, node, d, generation); err != nil && ctx.Err() != nil {
				return ctx.Err()
			}
			continue
		}

		// Not demanded by the active routing graph.
		if !node.awake {
			continue
		}
		if node.observed == "starting" {
			// Cancel an in-progress startup right away when the user or graph no
			// longer needs this node; it has no active connections yet.
			if err := c.sleepHeavyNode(ctx, node, generation); err != nil && ctx.Err() != nil {
				return ctx.Err()
			}
			continue
		}
		activeChains, ok := loadChains()
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if !ok {
			node.timeIdle = time.Time{}
			continue
		}
		if chainContains(activeChains, node.plan.Name) {
			node.timeIdle = time.Time{}
			continue
		}
		if node.timeIdle.IsZero() {
			node.timeIdle = now
			continue
		}
		if now.Sub(node.timeIdle) < heavyIdleTimeout {
			continue
		}
		if err := c.sleepHeavyNode(ctx, node, generation); err != nil && ctx.Err() != nil {
			return ctx.Err()
		}
	}
	return nil
}

func chainContains(chains [][]string, name string) bool {
	for _, chain := range chains {
		for _, member := range chain {
			if member == name {
				return true
			}
		}
	}
	return false
}

func (c *runtimeCoordinator) pruneFailedFallbackPins(graph RoutingGraph, heavy map[string]HeavyNodeState) {
	for group, pin := range c.nodeSelected {
		if pin == "" {
			continue
		}
		g, ok := graph.Groups[group]
		if !ok || strings.ToLower(g.Type) != "fallback" || g.Fixed != "" {
			continue
		}
		// Keep the pin while the target (or its dialer-proxy chain) still has
		// a sleeping or starting heavy node; mihomo may have cleared Fixed only
		// because the listener was not ready yet.
		if hasUnreadyHeavyTarget(graph, heavy, pin) {
			continue
		}
		if alive, known := g.Alive[pin]; known && !alive {
			delete(c.nodeSelected, group)
		}
	}
}

func hasUnreadyHeavyTarget(graph RoutingGraph, heavy map[string]HeavyNodeState, target string) bool {
	seen := map[string]bool{}
	for name := target; name != "" && !seen[name]; name = graph.DialerProxies[name] {
		seen[name] = true
		if st, isHeavy := heavy[name]; isHeavy && !st.Running {
			return true
		}
	}
	return false
}

func (c *runtimeCoordinator) clearFailedPins(pins map[string]string) {
	for group, target := range pins {
		if c.nodeSelected[group] == target {
			delete(c.nodeSelected, group)
		}
	}
}

func (c *runtimeCoordinator) probeGroupsUnavailable(ctx context.Context, probes []GroupProbe) {
	if c.nodeOptions == nil || c.nodeOptions.Inspection == nil || ctx.Err() != nil {
		return
	}
	for i := len(probes) - 1; i >= 0; i-- {
		probe := probes[i]
		probeCtx, cancel := context.WithTimeout(ctx, time.Second)
		_, _ = c.nodeOptions.Inspection.ProbeProxy(probeCtx, probe.Proxy, probe)
		cancel()
	}
}

func (c *runtimeCoordinator) probeAlwaysOnNode(ctx context.Context, node *nodeRuntime) error {
	if c.nodeOptions == nil || c.nodeOptions.Inspection == nil {
		return nil
	}
	graph, err := c.nodeOptions.Inspection.RoutingGraph(ctx)
	if err != nil {
		return err
	}
	probes := collectNodeProbes(graph, node.plan.Name)
	for _, probe := range probes {
		probeCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
		_, _ = c.nodeOptions.Inspection.ProbeProxy(probeCtx, probe.Proxy, probe)
		cancel()
		if ctx.Err() != nil {
			return ctx.Err()
		}
	}
	return nil
}

// notifyNodeStrategyChanged asks mihomo to re-probe proxy groups referencing
// this ByeDPI node immediately after a background strategy switch.
func (c *runtimeCoordinator) notifyNodeStrategyChanged(ctx context.Context, node *nodeRuntime) {
	if c.nodeOptions == nil || c.nodeOptions.Inspection == nil || ctx.Err() != nil {
		return
	}
	graph, err := c.nodeOptions.Inspection.RoutingGraph(ctx)
	if err != nil || ctx.Err() != nil {
		return
	}
	for _, probe := range collectNodeProbes(graph, node.plan.Name) {
		probeCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
		_, _ = c.nodeOptions.Inspection.ProbeProxy(probeCtx, probe.Proxy, probe)
		cancel()
		if ctx.Err() != nil {
			return
		}
	}
	if groups := ReachableFallbackGroups(graph, c.nodeSelected); len(groups) > 0 {
		_ = c.nodeOptions.Inspection.RefreshFallbackGroups(ctx, groups)
	}
}

// nodeDeadInRoutingGraph reports true when at least one auto-tested mihomo
// group tracks nodeName (or a proxy chained through it), every tracked
// reference is reported dead, and at least one other member in a group is alive
// (or the group has no alive alternative while the network itself is up).
func nodeDeadInRoutingGraph(graph RoutingGraph, nodeName string) bool {
	sawTracked := false
	for _, g := range graph.Groups {
		kind := strings.ToLower(g.Type)
		if kind != "fallback" && kind != "url-test" && kind != "load-balance" {
			continue
		}
		for _, member := range g.Members {
			if !proxyDependsOn(graph, member, nodeName) {
				continue
			}
			alive, known := g.Alive[member]
			if !known {
				continue
			}
			sawTracked = true
			if alive {
				return false
			}
		}
	}
	return sawTracked
}

func collectNodeProbes(graph RoutingGraph, nodeName string) []GroupProbe {
	var probes []GroupProbe
	for _, g := range graph.Groups {
		kind := strings.ToLower(g.Type)
		if kind != "fallback" && kind != "url-test" && kind != "load-balance" {
			continue
		}
		for _, member := range g.Members {
			if proxyDependsOn(graph, member, nodeName) {
				probes = appendGroupProbe(probes, GroupProbe{
					Proxy:          member,
					TestURL:        g.TestURL,
					ExpectedStatus: g.ExpectedStatus,
				})
			}
		}
	}
	return probes
}

func proxyDependsOn(graph RoutingGraph, proxyName, target string) bool {
	seen := map[string]bool{}
	for name := proxyName; name != "" && !seen[name]; name = graph.DialerProxies[name] {
		seen[name] = true
		if name == target {
			return true
		}
	}
	return false
}

func (c *runtimeCoordinator) wakeHeavyNode(ctx context.Context, node *nodeRuntime, d NodeDemand, generation uint64) error {
	err := c.nodeOperation(ctx, node.plan.ID, "node.wake", func(operation context.Context) error {
		wakeErr := c.launchNode(operation, node, true)
		if wakeErr == nil {
			node.timeIdle = time.Time{}
			node.nextProbeAt = time.Time{}
			node.pendingExplicit = d.Explicit
			node.pendingProbes = append([]GroupProbe(nil), d.Probes...)
			if len(d.Pins) > 0 {
				node.pendingPins = make(map[string]string, len(d.Pins))
				for g, target := range d.Pins {
					node.pendingPins[g] = target
				}
			} else {
				node.pendingPins = nil
			}
			wakeErr = c.commitNodeState(generation)
			if wakeErr == nil {
				return nil
			}
		}
		cleanup, done := context.WithTimeout(context.Background(), c.cleanupTimeout)
		defer done()
		stopErr := c.nodeOptions.Adapter.Stop(cleanup, node.plan.ID)
		node.awake = false
		node.observed = "sleeping"
		node.pendingProbes = nil
		node.pendingPins = nil
		node.pendingExplicit = false
		if stopErr != nil {
			node.observed = "unknown"
		}
		c.clearFailedPins(d.Pins)
		node.wakeFailures++
		node.retryUntil = c.now().Add(wakeBackoff(node.wakeFailures))
		c.nextDemandCheck = c.now()
		return errors.Join(wakeErr, stopErr)
	})
	if err != nil {
		c.probeGroupsUnavailable(ctx, d.Probes)
	}
	return err
}

func (c *runtimeCoordinator) sleepHeavyNode(ctx context.Context, node *nodeRuntime, generation uint64) error {
	return c.nodeOperation(ctx, node.plan.ID, "node.sleep", func(operation context.Context) error {
		if err := c.nodeOptions.Adapter.Stop(operation, node.plan.ID); err != nil {
			return err
		}
		wasRunning := node.observed == "running"
		node.awake = false
		node.observed = "sleeping"
		node.timeIdle = time.Time{}
		node.pendingProbes = nil
		node.pendingPins = nil
		node.pendingExplicit = false
		if err := c.commitNodeState(generation); err != nil {
			var restoreErr error
			if wasRunning && c.nodeGenerationCurrent(generation) {
				cleanup, done := context.WithTimeout(context.Background(), c.cleanupTimeout)
				defer done()
				restoreErr = c.launchNode(cleanup, node)
			}
			return errors.Join(err, restoreErr)
		}
		return nil
	})
}

func (c *runtimeCoordinator) failHeavyWake(ctx context.Context, node *nodeRuntime, generation uint64) error {
	probes := append([]GroupProbe(nil), node.pendingProbes...)
	pins := node.pendingPins
	err := c.nodeOperation(ctx, node.plan.ID, "node.sleep", func(operation context.Context) error {
		cleanup, done := context.WithTimeout(context.Background(), c.cleanupTimeout)
		defer done()
		stopErr := c.nodeOptions.Adapter.Stop(cleanup, node.plan.ID)
		node.awake = false
		node.observed = "sleeping"
		node.timeIdle = time.Time{}
		node.pendingProbes = nil
		node.pendingPins = nil
		node.pendingExplicit = false
		if stopErr != nil {
			node.observed = "unknown"
		}
		c.clearFailedPins(pins)
		node.wakeFailures++
		node.retryUntil = c.now().Add(wakeBackoff(node.wakeFailures))
		c.nextDemandCheck = c.now()
		commitErr := c.commitNodeState(generation)
		return errors.Join(stopErr, commitErr)
	})
	// Notify mihomo that this stopped heavy node is unavailable for its groups
	// so fallback routes away immediately even before its first scheduled check.
	c.probeGroupsUnavailable(ctx, probes)
	return err
}

func (c *runtimeCoordinator) commitNodeState(generation uint64) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.epoch != generation || c.closed || c.document.Applied == nil || !c.document.Desired.Running {
		return ErrSuperseded
	}
	next := cloneDocument(c.document)
	next.Applied.Nodes = c.persistedNodes()
	if e := c.nodeMutation; e != nil {
		if e.ctx.Err() != nil {
			return e.ctx.Err()
		}
		if next.Pending == nil || next.Pending.OperationID != e.receipt.OperationID {
			return ErrSuperseded
		}
		receipt := e.receipt
		receipt.Status = "succeeded"
		next.Receipts = appendReceipt(next.Receipts, receipt)
		next.Pending = nil
	}
	err := c.saveLocked(next)
	if err == nil && c.nodeMutation != nil {
		c.nodeMutation.receipt.Status = "succeeded"
	}
	return err
}

func (c *runtimeCoordinator) nextNodeDelay() time.Duration {
	c.commands.Lock()
	defer c.commands.Unlock()
	delay := 30 * time.Second
	now := c.now()
	consider := func(at time.Time) {
		if at.IsZero() {
			return
		}
		remaining := at.Sub(now)
		if remaining < 0 {
			remaining = 0
		}
		if remaining < delay {
			delay = remaining
		}
	}
	for _, node := range c.nodes {
		if node.pending {
			return 0
		}
		if node.awake {
			consider(node.nextObservation)
			if node.auto != nil {
				consider(node.nextSelectionAt)
			}
		}
	}
	if c.hasHeavyNodes() {
		consider(c.nextDemandCheck)
	}
	return delay
}

func (c *runtimeCoordinator) nodeGenerationCurrent(generation uint64) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return !c.closed && c.epoch == generation && c.document.Desired.Running
}

func (c *runtimeCoordinator) observeNode(ctx context.Context, node *nodeRuntime, generation uint64) error {
	now := c.now()
	if now.Before(node.nextObservation) {
		return nil
	}
	if isDemandManaged(node.plan) {
		return c.observeHeavyNode(ctx, node, generation)
	}
	node.nextObservation = now.Add(30 * time.Second)
	observation, err := c.nodeOptions.Adapter.Observe(ctx, node.plan.ID)
	if err != nil {
		node.observed = "unknown"
		return err
	}
	if observation.State == "running" && node.observed == "starting" {
		listening, listenErr := c.nodeOptions.Adapter.Listening(ctx, node.plan)
		if listenErr != nil {
			node.nextObservation = now.Add(time.Second)
			return listenErr
		}
		if listening {
			node.observed = "running"
			node.restartFailures = 0
			node.retryUntil = time.Time{}
			if isHeavyNode(node.plan.Type) {
				if err := c.probeAlwaysOnNode(ctx, node); err != nil && ctx.Err() != nil {
					return ctx.Err()
				}
			}
		} else if now.Before(node.startDeadline) {
			node.nextObservation = now.Add(time.Second)
			return nil
		} else {
			observation.State = "degraded"
		}
	}
	if observation.State != "running" {
		wasStarting := node.observed == "starting"
		node.observed = observation.State
		if now.Before(node.retryUntil) {
			return nil
		}
		backoff := func(failures int) time.Duration {
			if isHeavyNode(node.plan.Type) {
				return wakeBackoff(failures)
			}
			return time.Second * time.Duration(min(30, 1<<min(failures-1, 5)))
		}
		if wasStarting && node.restartFailures > 0 {
			_ = c.nodeOptions.Adapter.Stop(ctx, node.plan.ID)
			node.observed = "degraded"
			node.restartFailures++
			node.retryUntil = c.now().Add(backoff(node.restartFailures - 1))
			node.nextObservation = node.retryUntil
			return nil
		}
		_ = c.nodeOptions.Adapter.Stop(ctx, node.plan.ID)
		async := isHeavyNode(node.plan.Type)
		if err = c.launchNode(ctx, node, async); err != nil {
			node.observed = "degraded"
			node.restartFailures++
			node.retryUntil = c.now().Add(backoff(node.restartFailures))
			node.nextObservation = node.retryUntil
			return err
		}
		if async {
			node.restartFailures++
		}
	}
	return nil
}

func (c *runtimeCoordinator) observeHeavyNode(ctx context.Context, node *nodeRuntime, generation uint64) error {
	now := c.now()
	observation, err := c.nodeOptions.Adapter.Observe(ctx, node.plan.ID)
	if err != nil {
		node.observed = "unknown"
		node.nextObservation = now.Add(5 * time.Second)
		return err
	}
	if observation.State != "running" {
		return c.failHeavyWake(ctx, node, generation)
	}
	if node.observed != "starting" {
		node.nextObservation = now.Add(30 * time.Second)
		return nil
	}
	listening, listenErr := c.nodeOptions.Adapter.Listening(ctx, node.plan)
	if listenErr != nil {
		node.nextObservation = now.Add(heavyStartPollInterval)
		return listenErr
	}
	if !listening {
		if !now.Before(node.startDeadline) {
			return c.failHeavyWake(ctx, node, generation)
		}
		node.nextObservation = now.Add(heavyStartPollInterval)
		return nil
	}

	// Listener is open. Probe the exact TestURL of every non-select group that
	// demanded this node, from leaf to outer group, so mihomo updates
	// AliveForTestUrl bottom-up.
	if len(node.pendingProbes) > 0 && c.nodeOptions.Inspection != nil {
		if now.Before(node.nextProbeAt) {
			node.nextObservation = node.nextProbeAt
			return nil
		}
		anyPassed := false
		for i := len(node.pendingProbes) - 1; i >= 0; i-- {
			probe := node.pendingProbes[i]
			probeCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
			ok, probeErr := c.nodeOptions.Inspection.ProbeProxy(probeCtx, probe.Proxy, probe)
			cancel()
			if ctx.Err() != nil {
				return ctx.Err()
			}
			if probeErr == nil && ok {
				anyPassed = true
			}
		}
		if !anyPassed && (!node.pendingExplicit || len(node.pendingPins) > 0) {
			if c.now().Before(node.startDeadline) {
				node.nextProbeAt = c.now().Add(heavyProbeRetryInterval)
				node.nextObservation = node.nextProbeAt
				return nil
			}
			return c.failHeavyWake(ctx, node, generation)
		}
	}

	if len(node.pendingPins) > 0 && c.nodeOptions.Inspection != nil {
		if pinner, ok := c.nodeOptions.Inspection.(GroupPinner); ok {
			for group, target := range node.pendingPins {
				_ = pinner.PinGroup(ctx, group, target)
			}
		}
	}

	node.observed = "running"
	node.wakeFailures = 0
	node.restartFailures = 0
	node.timeIdle = time.Time{}
	node.pendingProbes = nil
	node.pendingPins = nil
	node.pendingExplicit = false
	node.nextObservation = c.now().Add(30 * time.Second)
	return nil
}
