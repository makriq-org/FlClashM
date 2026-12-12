package backend

import (
	"context"
	"errors"
	"fmt"
	"time"
)

func (c *runtimeCoordinator) install(e *execution, plan *RuntimePlan, running bool) error {
	if err := c.cleanup(); err != nil {
		return err
	}
	if err := c.current(e); err != nil {
		return err
	}
	if plan != nil {
		// Preparation replaces node definitions and engine configuration; until
		// every step succeeded, neither belongs to any plan.
		c.residentDigest = ""
		steps := []func() error{func() error { return c.transports.Prepare(e.ctx, plan) }}
		if running || c.keepNodesWarm {
			steps = append(steps, func() error { return c.transports.Start(e.ctx, plan) })
		}
		steps = append(steps, func() error { return c.engine.Apply(e.ctx, plan) })
		for _, step := range steps {
			if err := step(); err != nil {
				return err
			}
			if err := c.current(e); err != nil {
				return err
			}
		}
		c.residentDigest = plan.Digest()
	}
	if running {
		if err := c.startRuntime(e, plan); err != nil {
			return err
		}
	} else if !c.keepNodesWarm {
		// Headless recovery after Stop never recreates a UI preparation lease.
		if err := c.transports.Stop(e.ctx); err != nil {
			return err
		}
	}
	return c.observe(e.ctx, running)
}

func (c *runtimeCoordinator) startRuntime(e *execution, plan *RuntimePlan) error {
	if err := c.engine.Start(e.ctx); err != nil {
		return err
	}
	if err := c.current(e); err != nil {
		return err
	}
	if err := c.platform.Start(e.ctx, plan); err != nil {
		return err
	}
	if err := c.platformStarted(e.ctx); err != nil {
		return err
	}
	return c.current(e)
}

// Stopping VPN pauses reserve automation, but ordinary prepared processes stay
// available for UI latency checks, as they did before the backend migration.
func (c *runtimeCoordinator) stopPreparedRuntime() error {
	ctx, cancel := context.WithTimeout(context.Background(), c.cleanupTimeout)
	defer cancel()
	platformErr := c.platform.Stop(ctx)
	engineErr := c.engine.Stop(ctx)
	var nodeErr error
	for _, node := range c.nodes {
		if isDemandManaged(node.plan) {
			if node.awake {
				err := c.nodeOptions.Adapter.Stop(ctx, node.plan.ID)
				nodeErr = errors.Join(nodeErr, err)
				node.awake = false
				node.observed = "sleeping"
				if err != nil {
					node.observed = "unknown"
				}
			}
			node.timeIdle = time.Time{}
			node.wakeFailures = 0
			node.retryUntil = time.Time{}
			node.pendingProbes = nil
			node.pendingPins = nil
			node.pendingExplicit = false
		}
	}
	c.publishNodes()
	err := errors.Join(platformErr, engineErr, nodeErr)
	c.mu.Lock()
	c.startedAt = 0
	c.observed = Observation{State: "stopped"}
	if err != nil {
		c.observed = Observation{State: "unknown", Message: "runtime cleanup failed"}
	}
	c.mu.Unlock()
	return err
}

func (c *runtimeCoordinator) cleanup() error {
	c.mu.Lock()
	if c.nodeCancel != nil {
		c.nodeCancel()
		c.nodeCancel = nil
	}
	c.mu.Unlock()
	ctx, cancel := context.WithTimeout(context.Background(), c.cleanupTimeout)
	defer cancel()
	// Run every cleanup step even if an earlier adapter fails.
	platformErr := c.platform.Stop(ctx)
	engineErr := c.engine.Stop(ctx)
	transportErr := c.transports.Stop(ctx)
	c.mu.Lock()
	c.startedAt = 0
	c.observed = Observation{State: "stopped"}
	if platformErr != nil || engineErr != nil || transportErr != nil {
		c.observed = Observation{State: "unknown", Message: "runtime cleanup failed"}
	}
	c.mu.Unlock()
	return errors.Join(platformErr, engineErr, transportErr)
}

func (c *runtimeCoordinator) observe(ctx context.Context, running bool) error {
	expected := "stopped"
	if running {
		expected = "running"
	}
	transportExpected := expected
	if !running && c.keepNodesWarm && c.nodesExecuting {
		// Prepared nodes are live even with VPN stopped. The execution flag is
		// intent, not evidence that their processes survived.
		transportExpected = "running"
	}
	readers := []struct {
		read     func(context.Context) (Observation, error)
		expected string
	}{
		{c.engine.Observe, expected},
		{c.transports.Observe, transportExpected},
		{c.platform.Observe, expected},
	}
	for _, read := range readers {
		observation, err := read.read(ctx)
		if err != nil {
			return err
		}
		if observation.State != read.expected {
			return fmt.Errorf("runtime observed %s, expected %s", observation.State, read.expected)
		}
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	c.observed = Observation{State: expected}
	if running && c.startedAt == 0 {
		c.startedAt = time.Now().UnixMilli()
	}
	return nil
}

func (c *runtimeCoordinator) rollback(e *execution, previous Document) error {
	if err := c.cleanup(); err != nil {
		return err
	}
	// Supersession requires cleanup, but must not restart after a newer Stop.
	// Explicit cancellation without a replacement restores the previous plan.
	c.mu.Lock()
	superseded := c.epoch != e.epoch || c.closed
	c.mu.Unlock()
	if superseded {
		return nil
	}
	ctx, cancel := context.WithTimeout(context.Background(), c.cleanupTimeout)
	defer cancel()
	rollback := &execution{ctx: ctx, epoch: e.epoch}
	if previous.Applied == nil {
		return nil
	}
	plan, err := RestorePlan(previous.Applied.Plan)
	if err != nil {
		return err
	}
	running := previous.Applied.Running && previous.Desired.Running
	rebuilt := false
	if compiler, ok := c.compiler.(interface{ CanRestorePlan(*RuntimePlan) bool }); ok && !compiler.CanRestorePlan(plan) {
		plan, err = c.compile(ctx, previous.Applied.Input, e.epoch)
		if err != nil {
			return err
		}
		if plan == nil || plan.Generation() != e.epoch || !compiler.CanRestorePlan(plan) {
			return errors.New("could not rebuild previous plan with current security policy")
		}
		rebuilt = true
	}
	if err = c.install(rollback, plan, running); err != nil {
		c.residentDigest = ""
		return errors.Join(err, c.cleanup())
	}
	if !rebuilt && running == previous.Applied.Running {
		return nil
	}
	c.mu.Lock()
	if c.closed || c.epoch != e.epoch {
		c.mu.Unlock()
		return errors.Join(ErrSuperseded, c.cleanup())
	}
	restored := cloneDocument(c.document)
	restored.Applied.Plan = plan.Data()
	restored.Applied.Running = running
	restored.Applied.Nodes = c.persistedNodes()
	err = c.saveLocked(restored)
	c.mu.Unlock()
	if err != nil {
		// A rebuilt generation is usable only once its applied plan is durable.
		c.residentDigest = ""
		return errors.Join(err, c.cleanup())
	}
	return nil
}

// Preparation has no runtime side effects. A non-cooperative parser must not
// block Stop; its late result is discarded, while a single slot bounds retained
// inputs and prevents parallel use of an engine parser with shared caches.
func (c *runtimeCoordinator) compile(ctx context.Context, input Input, generation uint64) (*RuntimePlan, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	select {
	case c.compileSlots <- struct{}{}:
		if err := ctx.Err(); err != nil {
			<-c.compileSlots
			return nil, err
		}
	case <-ctx.Done():
		return nil, ctx.Err()
	}
	type result struct {
		plan *RuntimePlan
		err  error
	}
	done := make(chan result, 1)
	go func() {
		defer func() { <-c.compileSlots }()
		plan, err := c.compiler.Compile(ctx, input, generation)
		done <- result{plan, err}
	}()
	select {
	case outcome := <-done:
		return outcome.plan, outcome.err
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}
