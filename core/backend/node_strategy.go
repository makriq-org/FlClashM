package backend

import (
	"bytes"
	"context"
	"crypto/md5"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strconv"
	"strings"
	"time"
)

const (
	strategySelectionRevision = 4
	partialCacheTTL           = 2 * time.Hour
	partialRecheckAfter       = 2 * time.Hour
	recheckConfirmDelay       = 90 * time.Second
	reactiveRecheckCooldown   = 10 * time.Minute
	reactiveRecheckGrace      = 2 * time.Minute
)

type probeCleanupError struct{ err error }

func (e probeCleanupError) Error() string { return "probe cleanup: " + e.err.Error() }
func (e probeCleanupError) Unwrap() error { return e.err }

func isProbeBatchTimeout(err error) bool {
	var cleanupErr probeCleanupError
	return errors.Is(err, context.DeadlineExceeded) && !errors.As(err, &cleanupErr)
}

type autoOptions struct {
	Mode       string   `json:"mode"`
	Args       string   `json:"args"`
	Strategies []string `json:"strategies"`
	Test       struct {
		URLs        []string `json:"urls"`
		SNI         string   `json:"sni"`
		Resolver    string   `json:"resolver"`
		Resolvers   []string `json:"resolvers,omitempty"`
		Timeout     int64    `json:"timeout"`
		Requests    int      `json:"requests"`
		Concurrency int      `json:"concurrency"`
		Ratio       float64  `json:"min-success-ratio"`
	} `json:"strategyTest"`
	Selection struct {
		Concurrency int   `json:"concurrency"`
		Foreground  int64 `json:"foreground-timeout"`
		Background  bool  `json:"background"`
	} `json:"selection"`
	Cache struct {
		TTL      int64 `json:"ttl"`
		Recheck  int64 `json:"recheck-after"`
		Failures int   `json:"failure-threshold"`
		Retry    int64 `json:"retry-after"`
	} `json:"cache"`
	Fallback string `json:"fallbackArgs"`
}

func (o autoOptions) testResolvers() []string {
	if len(o.Test.Resolvers) > 0 {
		return o.Test.Resolvers
	}
	if strings.TrimSpace(o.Test.Resolver) != "" {
		return []string{o.Test.Resolver}
	}
	return nil
}

func (o autoOptions) batchTimeout(strategies []string) time.Duration {
	base := time.Duration(o.Test.Timeout) * time.Second
	if base <= 0 {
		base = 5 * time.Second
	}
	conc := max(1, o.Test.Concurrency)
	waves := (len(o.Test.URLs) + conc - 1) / conc
	if waves < 1 {
		waves = 1
	}
	maxAttempts := max(1, o.Test.Requests)
	for _, s := range strategies {
		if attempts := strategyAutoAttempts(s); attempts > maxAttempts {
			maxAttempts = attempts
		}
	}
	perAttempt := base
	if maxAttempts > 1 && perAttempt > 3*time.Second {
		perAttempt = 3 * time.Second
	}
	budget := perAttempt * time.Duration(maxAttempts) * time.Duration(waves)
	if maxAttempts > 1 {
		budget += 2 * time.Second
	}
	if budget > 150*time.Second {
		budget = 150 * time.Second
	}
	return budget
}

func (o autoOptions) cacheTTL(partial bool) time.Duration {
	ttl := time.Duration(o.Cache.TTL) * time.Second
	if ttl <= 0 {
		ttl = 7 * 24 * time.Hour
	}
	if partial && ttl > partialCacheTTL {
		return partialCacheTTL
	}
	return ttl
}

func (o autoOptions) cacheRecheck(partial bool) time.Duration {
	recheck := time.Duration(o.Cache.Recheck) * time.Second
	if recheck <= 0 {
		recheck = 24 * time.Hour
	}
	if partial && recheck > partialRecheckAfter {
		return partialRecheckAfter
	}
	return recheck
}

func (o autoOptions) baseRetryDelay() time.Duration {
	retry := time.Duration(o.Cache.Retry) * time.Second
	if retry <= 0 {
		retry = 5 * time.Minute
	}
	return retry
}

// strategyRetryBackoff scales retry intervals after repeated failed scans:
// 1st failure -> base (5m), 2nd -> 3*base (15m), 3rd+ -> 12*base (1h).
func strategyRetryBackoff(failures int, base time.Duration) time.Duration {
	if base <= 0 {
		base = 5 * time.Minute
	}
	switch {
	case failures <= 1:
		return base
	case failures == 2:
		return 3 * base
	default:
		return 12 * base
	}
}

func autoFingerprint(abi string, options autoOptions) string {
	ratio := strconv.FormatFloat(options.Test.Ratio, 'f', -1, 64)
	if !strings.ContainsAny(ratio, ".eE") {
		ratio += ".0"
	}
	source := struct {
		Release     string          `json:"release"`
		Strategies  []string        `json:"strategies"`
		URLs        []string        `json:"urls"`
		SNI         string          `json:"sni"`
		Resolver    string          `json:"resolver"`
		Resolvers   []string        `json:"resolvers,omitempty"`
		Timeout     int64           `json:"timeout"`
		Requests    int             `json:"requests"`
		Concurrency int             `json:"concurrency"`
		Ratio       json.RawMessage `json:"minSuccessRatio"`
		Fallback    string          `json:"fallbackStrategy"`
	}{
		abi + "git-97bdf6b4735ae0d004bed76aee4af0372cd55ab7",
		options.Strategies,
		options.Test.URLs,
		options.Test.SNI,
		options.Test.Resolver,
		options.testResolvers(),
		options.Test.Timeout,
		options.Test.Requests,
		options.Test.Concurrency,
		json.RawMessage(ratio),
		options.Fallback,
	}
	var data bytes.Buffer
	encoder := json.NewEncoder(&data)
	encoder.SetEscapeHTML(false)
	_ = encoder.Encode(source)
	sum := sha256.Sum256(bytes.TrimSuffix(data.Bytes(), []byte{'\n'}))
	return hex.EncodeToString(sum[:])
}

func (n *nodeRuntime) resetSelectionRun() {
	n.baselineReady = false
	n.directOK = nil
	n.directBlocked = nil
	n.testedStrategies = map[string]bool{}
	n.priorityCandidates = nil
	n.bestPartialStrategy = ""
	n.bestPartialScore = strategyScore{}
}

func (c *runtimeCoordinator) preparePriorityCandidates(ctx context.Context, n *nodeRuntime, fingerprint, scope, skip string) {
	seen := map[string]bool{}
	if skip != "" {
		seen[skip] = true
	}
	add := func(strategy string) {
		if strategy == "" || seen[strategy] {
			return
		}
		seen[strategy] = true
		n.priorityCandidates = append(n.priorityCandidates, strategy)
	}
	// Check the currently running / fallback strategy first so a working
	// fallback is verified in place without restarting ciadpi.
	add(n.strategy)
	add(n.auto.Fallback)
	if reader, ok := c.nodeOptions.Cache.(RecentStrategyReader); ok {
		if recent, err := reader.RecentVerified(ctx, n.plan.ID, fingerprint, scope, strategySelectionRevision); err == nil {
			add(recent)
		}
	}
}

func (c *runtimeCoordinator) selectForeground(ctx context.Context, n *nodeRuntime) error {
	scope, err := c.nodeOptions.Inspection.NetworkScope(ctx)
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if err != nil || scope == "" {
		scope = "default"
	}
	if n.scope != scope {
		n.lastReactiveRecheckAt = time.Time{}
	}
	n.scope = scope
	options := n.auto
	fingerprint := autoFingerprint(c.nodeOptions.ABI, *options)
	cached, _ := c.nodeOptions.Cache.Read(ctx, n.plan.ID, scope)
	valid := cached.Fingerprint == fingerprint && cached.SelectionRevision == strategySelectionRevision
	n.cache = cached
	n.pending = false
	n.recheck = false
	n.nextStrategy = 0
	n.nextSelectionAt = time.Time{}
	n.selectionFailures = 0
	n.resetSelectionRun()
	now := c.now()
	if valid && cached.Verified && now.Sub(cached.CheckedAt) <= options.cacheTTL(cached.Partial) {
		n.strategy = cached.Strategy
		recheckAfter := options.cacheRecheck(cached.Partial)
		if now.Sub(cached.CheckedAt) >= recheckAfter {
			if cached.Partial {
				// Partial cache is due for a fresh search to upgrade to 100%.
				n.pending = true
				n.recheck = false
				c.preparePriorityCandidates(ctx, n, fingerprint, scope, "")
			} else if cached.Failures > 0 && !cached.LastFailureAt.IsZero() && now.Before(cached.LastFailureAt.Add(recheckConfirmDelay)) {
				n.nextSelectionAt = cached.LastFailureAt.Add(recheckConfirmDelay)
			} else {
				n.recheck = true
				n.pending = true
			}
		} else if cached.Failures > 0 {
			if !cached.LastFailureAt.IsZero() && now.Before(cached.LastFailureAt.Add(recheckConfirmDelay)) {
				n.nextSelectionAt = cached.LastFailureAt.Add(recheckConfirmDelay)
			} else {
				n.recheck = true
				n.pending = true
			}
		} else {
			n.nextSelectionAt = cached.CheckedAt.Add(recheckAfter)
		}
		return nil
	}
	start := 0
	priorFailures := 0
	if valid && !cached.Verified {
		priorFailures = cached.Failures
		retryDelay := strategyRetryBackoff(priorFailures, options.baseRetryDelay())
		if now.Sub(cached.CheckedAt) < retryDelay {
			n.strategy = cached.Strategy
			n.nextSelectionAt = cached.CheckedAt.Add(retryDelay)
			return nil
		}
		start = cached.NextIndex
		if start < 0 || start >= len(options.Strategies) {
			start = 0
		}
	}
	n.strategy = options.Fallback
	c.preparePriorityCandidates(ctx, n, fingerprint, scope, "")
	selected, partial, next, err := c.probeStrategies(ctx, n, start, time.Duration(options.Selection.Foreground)*time.Second)
	if err != nil {
		return err
	}
	verified := selected != ""
	failures := 0
	if verified {
		n.strategy = selected
		n.nextSelectionAt = now.Add(options.cacheRecheck(partial))
	} else {
		n.strategy = options.Fallback
		n.pending = options.Selection.Background && n.hasMoreStrategies(next)
		n.nextStrategy = next
		if n.pending {
			failures = priorFailures
		} else {
			failures = priorFailures + 1
			n.nextSelectionAt = now.Add(strategyRetryBackoff(failures, options.baseRetryDelay()))
		}
	}
	if next >= len(options.Strategies) {
		next = 0
	}
	n.cache = StrategyCache{
		Version:           1,
		Fingerprint:       fingerprint,
		Strategy:          n.strategy,
		CheckedAt:         now.UTC(),
		Failures:          failures,
		SelectionRevision: strategySelectionRevision,
		Verified:          verified,
		Partial:           partial,
		NextIndex:         next,
	}
	err = c.nodeOptions.Cache.Write(ctx, n.plan.ID, scope, n.cache)
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if err != nil {
		// Cache persistence is optional: the selected/fallback strategy is
		// already usable in memory. Probe cleanup failures above remain fatal.
		if diagnostics, ok := c.engine.(RuntimeDiagnostics); ok {
			diagnostics.RuntimeFailure("node.strategy.cache", err)
		}
		return nil
	}
	return nil
}

func (c *runtimeCoordinator) ensureDirectBaseline(ctx context.Context, n *nodeRuntime) (directPassFallback string, err error) {
	if n.baselineReady {
		return "", nil
	}
	pre, ok := c.nodeOptions.Adapter.(ProbePreResolver)
	if !ok {
		n.baselineReady = true
		return "", nil
	}
	options := n.auto
	directOK, directBlocked, measured := c.measureDirectBaseline(
		ctx,
		pre,
		options.Test.URLs,
		options.testResolvers(),
		options.Test.Timeout,
		options.Test.Concurrency,
	)
	if ctx.Err() != nil {
		return "", ctx.Err()
	}
	n.baselineReady = true
	if !measured {
		return "", nil
	}
	n.directOK = directOK
	n.directBlocked = directBlocked
	if len(directBlocked) == 0 && options.Fallback != "" {
		// Every test URL opened directly without DPI interference. Confirm
		// that the fallback strategy does not break direct access and keep it
		// without running a full strategy scan.
		probeCtx, cancel := context.WithTimeout(ctx, options.batchTimeout([]string{options.Fallback}))
		winner, _, _, err := c.probeBatch(probeCtx, n, []string{options.Fallback})
		cancel()
		if ctx.Err() != nil {
			return "", ctx.Err()
		}
		if err != nil && !isProbeBatchTimeout(err) {
			return "", err
		}
		if n.testedStrategies == nil {
			n.testedStrategies = map[string]bool{}
		}
		n.testedStrategies[options.Fallback] = true
		if err == nil && winner != "" {
			return winner, nil
		}
	}
	return "", nil
}

func (n *nodeRuntime) nextBatch(start int) ([]string, int) {
	if n.testedStrategies == nil {
		n.testedStrategies = map[string]bool{}
	}
	limit := n.auto.Selection.Concurrency
	if limit < 1 {
		limit = 1
	}
	batch := make([]string, 0, limit)
	if len(n.priorityCandidates) > 0 {
		remaining := n.priorityCandidates[:0]
		for _, candidate := range n.priorityCandidates {
			if n.testedStrategies[candidate] {
				continue
			}
			if len(batch) < limit {
				n.testedStrategies[candidate] = true
				batch = append(batch, candidate)
			} else {
				remaining = append(remaining, candidate)
			}
		}
		n.priorityCandidates = remaining
		if len(batch) > 0 {
			return batch, start
		}
	}
	next := start
	for next < len(n.auto.Strategies) && len(batch) < limit {
		candidate := n.auto.Strategies[next]
		next++
		if n.testedStrategies[candidate] {
			continue
		}
		n.testedStrategies[candidate] = true
		batch = append(batch, candidate)
	}
	return batch, next
}

func (n *nodeRuntime) hasMoreStrategies(next int) bool {
	for _, candidate := range n.priorityCandidates {
		if !n.testedStrategies[candidate] {
			return true
		}
	}
	for i := next; i < len(n.auto.Strategies); i++ {
		if !n.testedStrategies[n.auto.Strategies[i]] {
			return true
		}
	}
	return false
}

func (c *runtimeCoordinator) probeStrategies(ctx context.Context, n *nodeRuntime, start int, budget time.Duration) (string, bool, int, error) {
	options := n.auto
	if budget <= 0 {
		return "", false, start, nil
	}
	deadline := time.Now().Add(budget)
	if directFallback, err := c.ensureDirectBaseline(ctx, n); err != nil {
		return "", false, start, err
	} else if directFallback != "" {
		return directFallback, false, start, nil
	}
	next := start
	for n.hasMoreStrategies(next) {
		remaining := time.Until(deadline)
		if remaining < time.Second {
			break
		}
		var batch []string
		batch, next = n.nextBatch(next)
		if len(batch) == 0 {
			break
		}
		batchCtx, cancel := context.WithTimeout(ctx, min(remaining, options.batchTimeout(batch)))
		selected, bestPartial, bestScore, err := c.probeBatch(batchCtx, n, batch)
		cancel()
		if ctx.Err() != nil {
			return "", false, next, ctx.Err()
		}
		if bestPartial != "" && (n.bestPartialStrategy == "" || bestScore.betterPartialThan(n.bestPartialScore)) {
			n.bestPartialStrategy = bestPartial
			n.bestPartialScore = bestScore
		}
		if selected != "" {
			return selected, false, next, nil
		}
		if err != nil && !isProbeBatchTimeout(err) {
			return "", false, next, err
		}
	}
	if !n.hasMoreStrategies(next) && n.bestPartialStrategy != "" {
		return n.bestPartialStrategy, true, next, nil
	}
	return "", false, next, nil
}

func (c *runtimeCoordinator) probeBatch(ctx context.Context, n *nodeRuntime, strategies []string) (string, string, strategyScore, error) {
	child, cancel := context.WithCancel(ctx)
	defer cancel()
	type result struct {
		strategy string
		perfect  bool
		score    strategyScore
		err      error
	}
	results := make(chan result, len(strategies))
	ports := map[int]bool{}
	launches := []NodeLaunch{}
	for _, strategy := range strategies {
		port := 0
		for range len(strategies)*16 + 16 {
			candidate, err := c.nodeOptions.Adapter.AllocatePort(child)
			if err != nil {
				return "", "", strategyScore{}, err
			}
			if !ports[candidate] {
				ports[candidate] = true
				port = candidate
				break
			}
		}
		if port == 0 {
			return "", "", strategyScore{}, errors.New("cannot allocate distinct probe ports")
		}
		sum := md5.Sum([]byte(strategy))
		node := n.plan.Clone()
		node.ID += "-probe-" + hex.EncodeToString(sum[:])
		node.Port = port
		launches = append(launches, NodeLaunch{Node: node, Strategy: strategy, SNI: n.auto.Test.SNI, Probe: true})
	}
	hasBaseline := len(n.directBlocked) > 0
	for _, launch := range launches {
		go func(launch NodeLaunch) {
			outcome := func() result {
				err := c.nodeOptions.Adapter.Start(child, launch)
				if err == nil {
					err = c.waitListening(child, launch.Node)
				}
				var score strategyScore
				if err == nil {
					score, err = c.evaluateStrategy(child, launch.Node, StrategyProbe{
						URLs:            n.auto.Test.URLs,
						Timeout:         n.auto.Test.Timeout,
						Requests:        n.auto.Test.Requests,
						Concurrency:     n.auto.Test.Concurrency,
						MinSuccessRatio: n.auto.Test.Ratio,
						Resolver:        n.auto.Test.Resolver,
						Resolvers:       n.auto.testResolvers(),
						Strategy:        launch.Strategy,
						DirectOK:        n.directOK,
						DirectBlocked:   n.directBlocked,
					})
				}
				cleanup, done := context.WithTimeout(context.Background(), 15*time.Second)
				defer done()
				stopErr := c.nodeOptions.Adapter.Stop(cleanup, launch.Node.ID)
				if stopErr != nil {
					return result{err: probeCleanupError{err: stopErr}}
				}
				if err == nil && score.isPerfect(n.auto.Test.Ratio) {
					return result{strategy: launch.Strategy, perfect: true, score: score}
				}
				if err == nil && score.isValidPartial(hasBaseline) {
					return result{strategy: launch.Strategy, score: score}
				}
				return result{}
			}()
			results <- outcome
		}(launch)
	}

	selected := ""
	bestPartial := ""
	var bestPartialScore strategyScore
	var resultErr error
	for range launches {
		res := <-results
		if res.perfect && selected == "" {
			selected = res.strategy
			cancel()
		} else if !res.perfect && res.strategy != "" {
			if bestPartial == "" || res.score.betterPartialThan(bestPartialScore) {
				bestPartial = res.strategy
				bestPartialScore = res.score
			}
		}
		if res.err != nil {
			resultErr = errors.Join(resultErr, res.err)
		}
	}
	// Never discard a verified winning strategy because a sibling probe's
	// cleanup Stop returned an error; record the cleanup failure separately.
	if selected != "" {
		if resultErr != nil {
			if diagnostics, ok := c.engine.(RuntimeDiagnostics); ok {
				diagnostics.RuntimeFailure("node.strategy.cleanup", resultErr)
			}
		}
		return selected, bestPartial, bestPartialScore, nil
	}
	if resultErr != nil {
		return "", bestPartial, bestPartialScore, resultErr
	}
	if ctx.Err() != nil {
		return "", bestPartial, bestPartialScore, ctx.Err()
	}
	return "", bestPartial, bestPartialScore, nil
}

// This aggregate is internal to the coordinator. The host implements only the
// per-process NodeAdapter; it cannot install an independent supervising path.
func (c *runtimeCoordinator) continueSelection(ctx context.Context, node *nodeRuntime, generation uint64) error {
	options := node.auto
	if options == nil {
		node.pending = false
		return nil
	}
	if node.recheck {
		if pre, ok := c.nodeOptions.Adapter.(ProbePreResolver); ok {
			preCtx, preCancel := context.WithTimeout(ctx, 6*time.Second)
			pre.PreResolve(preCtx, options.Test.URLs, options.testResolvers())
			preCancel()
			if ctx.Err() != nil {
				return ctx.Err()
			}
		}
		probeCtx, cancel := context.WithTimeout(ctx, options.batchTimeout([]string{node.cache.Strategy}))
		selected, _, _, err := c.probeBatch(probeCtx, node, []string{node.cache.Strategy})
		cancel()
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if err != nil && !isProbeBatchTimeout(err) {
			return err
		}
		if selected != "" {
			now := c.now()
			node.cache.CheckedAt = now.UTC()
			node.cache.Failures = 0
			node.cache.LastFailureAt = time.Time{}
			node.pending = false
			node.recheck = false
			node.selectionFailures = 0
			node.nextSelectionAt = now.Add(options.cacheRecheck(node.cache.Partial))
			if err := c.nodeOptions.Cache.Write(ctx, node.plan.ID, node.scope, node.cache); err != nil {
				return err
			}
			c.notifyNodeStrategyChanged(ctx, node)
			return nil
		}
		now := c.now()
		node.cache.Failures++
		if node.cache.Failures < options.Cache.Failures {
			node.cache.LastFailureAt = now.UTC()
			node.pending = false
			node.recheck = false
			node.selectionFailures = 0
			node.nextSelectionAt = now.Add(recheckConfirmDelay)
			return c.nodeOptions.Cache.Write(ctx, node.plan.ID, node.scope, node.cache)
		}
		// Recheck confirmed the cached strategy is broken: start a fresh scan
		// skipping the failed strategy.
		broken := node.cache.Strategy
		node.recheck = false
		node.nextStrategy = 0
		node.cache.Failures = 0
		node.cache.LastFailureAt = time.Time{}
		node.resetSelectionRun()
		if broken != "" {
			node.testedStrategies[broken] = true
		}
		c.preparePriorityCandidates(ctx, node, node.cache.Fingerprint, node.scope, broken)
	}
	if directFallback, err := c.ensureDirectBaseline(ctx, node); err != nil {
		return err
	} else if directFallback != "" {
		return c.commitSelectedStrategy(ctx, node, generation, directFallback, true, false)
	}
	batch, end := node.nextBatch(node.nextStrategy)
	if len(batch) == 0 {
		if node.bestPartialStrategy != "" {
			return c.commitSelectedStrategy(ctx, node, generation, node.bestPartialStrategy, true, true)
		}
		return c.commitSelectedStrategy(ctx, node, generation, options.Fallback, false, false)
	}
	probeCtx, cancel := context.WithTimeout(ctx, options.batchTimeout(batch))
	selected, bestPartial, bestScore, err := c.probeBatch(probeCtx, node, batch)
	cancel()
	if ctx.Err() != nil {
		for _, s := range batch {
			delete(node.testedStrategies, s)
		}
		if end == node.nextStrategy {
			node.priorityCandidates = append(append([]string(nil), batch...), node.priorityCandidates...)
		}
		return ctx.Err()
	}
	if bestPartial != "" && (node.bestPartialStrategy == "" || bestScore.betterPartialThan(node.bestPartialScore)) {
		node.bestPartialStrategy = bestPartial
		node.bestPartialScore = bestScore
	}
	if err != nil && !isProbeBatchTimeout(err) {
		return err
	}
	node.nextStrategy = end
	if selected == "" && node.hasMoreStrategies(end) {
		node.cache.NextIndex = end
		if !node.cache.Verified {
			node.cache.CheckedAt = c.now().UTC()
			return c.nodeOptions.Cache.Write(ctx, node.plan.ID, node.scope, node.cache)
		}
		return nil
	}
	if selected != "" {
		return c.commitSelectedStrategy(ctx, node, generation, selected, true, false)
	}
	if node.bestPartialStrategy != "" {
		return c.commitSelectedStrategy(ctx, node, generation, node.bestPartialStrategy, true, true)
	}
	return c.commitSelectedStrategy(ctx, node, generation, options.Fallback, false, false)
}

func (c *runtimeCoordinator) commitSelectedStrategy(
	ctx context.Context,
	node *nodeRuntime,
	generation uint64,
	selected string,
	verified bool,
	partial bool,
) error {
	options := node.auto
	previous := node.cache
	previousStrategy := node.strategy
	now := c.now()
	failures := 0
	if !verified {
		failures = previous.Failures + 1
	}
	next := StrategyCache{
		Version:           1,
		Fingerprint:       previous.Fingerprint,
		Strategy:          selected,
		CheckedAt:         now.UTC(),
		Failures:          failures,
		SelectionRevision: strategySelectionRevision,
		Verified:          verified,
		Partial:           partial,
	}
	switched := selected != previousStrategy
	if switched {
		if err := c.nodeOptions.Adapter.Stop(ctx, node.plan.ID); err != nil {
			return err
		}
		node.strategy = selected
		if err := c.launchNode(ctx, node); err != nil {
			node.strategy = previousStrategy
			cleanup, done := context.WithTimeout(context.Background(), c.cleanupTimeout)
			defer done()
			_ = c.nodeOptions.Adapter.Stop(cleanup, node.plan.ID)
			var restoreErr error
			if c.nodeGenerationCurrent(generation) {
				restoreErr = c.launchNode(cleanup, node)
			}
			return errors.Join(err, restoreErr)
		}
	}
	if err := c.nodeOptions.Cache.Write(ctx, node.plan.ID, node.scope, next); err != nil {
		if switched {
			node.strategy = previousStrategy
			cleanup, done := context.WithTimeout(context.Background(), c.cleanupTimeout)
			defer done()
			stopErr := c.nodeOptions.Adapter.Stop(cleanup, node.plan.ID)
			var restoreErr error
			if c.nodeGenerationCurrent(generation) {
				restoreErr = c.launchNode(cleanup, node)
			}
			return errors.Join(err, stopErr, restoreErr)
		}
		return err
	}
	node.cache = next
	node.pending = false
	node.recheck = false
	node.selectionFailures = 0
	node.resetSelectionRun()
	if verified {
		node.nextSelectionAt = now.Add(options.cacheRecheck(partial))
	} else {
		node.nextSelectionAt = now.Add(strategyRetryBackoff(failures, options.baseRetryDelay()))
	}
	if switched || verified {
		c.notifyNodeStrategyChanged(ctx, node)
	}
	return nil
}
