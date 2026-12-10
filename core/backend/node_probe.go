package backend

import (
	"context"
	"errors"
	"math"
	"strings"
	"sync"
	"time"
)

type strategyScore struct {
	total         int
	passed        int
	blockedPassed int
	directBroken  int
	elapsed       time.Duration
}

func (s strategyScore) isPerfect(ratio float64) bool {
	if s.total <= 0 {
		return false
	}
	if ratio <= 0 || ratio > 1 {
		ratio = 1
	}
	required := int(math.Ceil(ratio * float64(s.total)))
	return s.passed >= required && s.directBroken == 0
}

func (s strategyScore) isValidPartial(hasBaseline bool) bool {
	return hasBaseline && s.blockedPassed > 0 && s.directBroken == 0
}

func (s strategyScore) betterPartialThan(other strategyScore) bool {
	if s.blockedPassed != other.blockedPassed {
		return s.blockedPassed > other.blockedPassed
	}
	if s.passed != other.passed {
		return s.passed > other.passed
	}
	if other.elapsed == 0 {
		return true
	}
	return s.elapsed < other.elapsed
}

// strategyAutoAttempts counts ciadpi -A / --auto group switches in a strategy.
// Strategies with internal auto-switching need 2–3 sequential connection
// attempts per URL so later groups can activate during probing.
func strategyAutoAttempts(strategy string) int {
	switches := 0
	for _, token := range strings.Fields(strategy) {
		if strings.HasPrefix(token, "-A") || token == "--auto" || strings.HasPrefix(token, "--auto=") {
			switches++
		}
	}
	if switches <= 0 {
		return 1
	}
	if switches == 1 {
		return 2
	}
	return 3
}

func (c *runtimeCoordinator) waitListening(ctx context.Context, node NodePlan) error {
	for {
		observation, err := c.nodeOptions.Adapter.Observe(ctx, node.ID)
		if err != nil {
			return err
		}
		if observation.State != "running" {
			return errors.New("external process exited during startup")
		}
		ready, err := c.nodeOptions.Adapter.Listening(ctx, node.Clone())
		if err != nil {
			return err
		}
		if ready {
			return nil
		}
		if err = c.wait(ctx, 25*time.Millisecond); err != nil {
			return err
		}
	}
}

func (c *runtimeCoordinator) measureDirectBaseline(
	ctx context.Context,
	pre ProbePreResolver,
	urls []string,
	resolvers []string,
	timeoutSec int64,
	concurrency int,
) (map[string]bool, map[string]bool, bool) {
	if len(urls) == 0 {
		return nil, nil, false
	}
	preCtx, preCancel := context.WithTimeout(ctx, 6*time.Second)
	pre.PreResolve(preCtx, urls, resolvers)
	preCancel()
	if ctx.Err() != nil {
		return nil, nil, false
	}
	if concurrency < 1 {
		concurrency = 1
	}
	concurrency = min(concurrency, len(urls))
	perURL := time.Duration(timeoutSec) * time.Second
	if perURL <= 0 || perURL > 4*time.Second {
		perURL = 4 * time.Second
	}
	type outcome struct {
		url    string
		passed bool
	}
	jobs := make(chan string, len(urls))
	for _, u := range urls {
		jobs <- u
	}
	close(jobs)
	results := make(chan outcome, len(urls))
	var workers sync.WaitGroup
	for range concurrency {
		workers.Go(func() {
			for address := range jobs {
				if ctx.Err() != nil {
					return
				}
				probeCtx, done := context.WithTimeout(ctx, perURL)
				passed, err := pre.ProbeDirect(probeCtx, NodeProbe{
					URL:            address,
					Resolvers:      resolvers,
					RequireSuccess: true,
				})
				done()
				results <- outcome{url: address, passed: passed && err == nil}
			}
		})
	}
	go func() { workers.Wait(); close(results) }()
	directOK := map[string]bool{}
	directBlocked := map[string]bool{}
	for res := range results {
		if res.passed {
			directOK[res.url] = true
		} else {
			directBlocked[res.url] = true
		}
	}
	if ctx.Err() != nil {
		return nil, nil, false
	}
	return directOK, directBlocked, true
}

func (c *runtimeCoordinator) evaluateStrategy(ctx context.Context, node NodePlan, probe StrategyProbe) (strategyScore, error) {
	start := time.Now()
	total := len(probe.URLs)
	if total == 0 {
		return strategyScore{}, nil
	}
	attempts := max(1, probe.Requests, strategyAutoAttempts(probe.Strategy))
	ratio := probe.MinSuccessRatio
	if ratio <= 0 || ratio > 1 {
		ratio = 1
	}
	required := int(math.Ceil(ratio * float64(total)))
	concurrency := probe.Concurrency
	if concurrency < 1 {
		concurrency = 1
	}
	concurrency = min(concurrency, total)
	hasBaseline := len(probe.DirectBlocked) > 0
	checkCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	jobs := make(chan string, total)
	for _, address := range probe.URLs {
		jobs <- address
	}
	close(jobs)
	type urlResult struct {
		url    string
		passed bool
	}
	results := make(chan urlResult, total)
	baseTimeout := time.Duration(probe.Timeout) * time.Second
	if baseTimeout <= 0 {
		baseTimeout = 5 * time.Second
	}
	perAttempt := baseTimeout
	if attempts > 1 && perAttempt > 3*time.Second {
		perAttempt = 3 * time.Second
	}
	var workers sync.WaitGroup
	for range concurrency {
		workers.Go(func() {
			for address := range jobs {
				if checkCtx.Err() != nil {
					return
				}
				passed := false
				for attempt := 0; attempt < attempts; attempt++ {
					if checkCtx.Err() != nil {
						return
					}
					probeCtx, done := context.WithTimeout(checkCtx, perAttempt)
					ok, err := c.nodeOptions.Adapter.Probe(probeCtx, NodeProbe{
						ID:             node.ID,
						Host:           node.Host,
						Port:           node.Port,
						URL:            address,
						Resolver:       probe.Resolver,
						Resolvers:      probe.Resolvers,
						Username:       node.Metadata["service-auth-user"],
						Password:       node.Metadata["service-auth-password"],
						RequireSuccess: true,
					})
					done()
					if ok && err == nil {
						passed = true
						break
					}
				}
				results <- urlResult{url: address, passed: passed}
			}
		})
	}
	go func() { workers.Wait(); close(results) }()
	score := strategyScore{total: total}
	completed := 0
	for res := range results {
		completed++
		if res.passed {
			score.passed++
			if probe.DirectBlocked[res.url] {
				score.blockedPassed++
			}
		} else if probe.DirectOK[res.url] {
			score.directBroken++
		}
		if hasBaseline {
			if score.directBroken > 0 {
				cancel()
			}
		} else if score.passed+total-completed < required {
			cancel()
		}
	}
	score.elapsed = time.Since(start)
	if ctx.Err() != nil {
		return score, ctx.Err()
	}
	return score, nil
}
