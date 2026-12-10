package backend

import (
	"context"
	"encoding/json"
	"errors"
	"maps"
	"reflect"
	"time"

	"golang.org/x/sync/errgroup"
)

type StrategyCache struct {
	Version           int       `json:"version,omitempty"`
	Fingerprint       string    `json:"fingerprint"`
	Strategy          string    `json:"strategy"`
	CheckedAt         time.Time `json:"checkedAt"`
	LastFailureAt     time.Time `json:"lastFailureAt,omitempty"`
	Failures          int       `json:"failures"`
	SelectionRevision int       `json:"selectionRevision"`
	Verified          bool      `json:"verified"`
	Partial           bool      `json:"partial,omitempty"`
	NextIndex         int       `json:"nextIndex"`
}

type StrategyCacheStore interface {
	Read(context.Context, string, string) (StrategyCache, error)
	Write(context.Context, string, string, StrategyCache) error
}

// RecentStrategyReader may optionally be implemented by StrategyCacheStore to
// try a recently verified strategy from a neighboring network scope first.
type RecentStrategyReader interface {
	RecentVerified(ctx context.Context, id, fingerprint, excludeScope string, revision int) (string, error)
}

type NodeOptions struct {
	Adapter    NodeAdapter
	Inspection RuntimeInspection
	Cache      StrategyCacheStore
	ABI        string
	Now        func() time.Time
	Wait       func(context.Context, time.Duration) error
	// ManualTicks lets a deterministic test host drive reconciliation explicitly.
	ManualTicks bool
}

type NodeSnapshot struct {
	ID       string `json:"nodeId"`
	Name     string `json:"name"`
	State    string `json:"state"`
	Awake    bool   `json:"awake"`
	Verified bool   `json:"strategyVerified,omitempty"`
	Pending  bool   `json:"selectionPending,omitempty"`
}

type NodePersisted struct {
	Awake bool `json:"awake"`
}

type nodeRuntime struct {
	plan                  NodePlan
	awake                 bool
	observed              string
	nextObservation       time.Time
	startDeadline         time.Time
	nextProbeAt           time.Time
	timeIdle              time.Time
	retryUntil            time.Time
	wakeFailures          int
	restartFailures       int
	pendingExplicit       bool
	pendingProbes         []GroupProbe
	pendingPins           map[string]string
	strategy              string
	auto                  *autoOptions
	cache                 StrategyCache
	scope                 string
	pending               bool
	nextStrategy          int
	recheck               bool
	nextSelectionAt       time.Time
	selectionFailures     int
	lastReactiveRecheckAt time.Time
	baselineReady         bool
	directOK              map[string]bool
	directBlocked         map[string]bool
	testedStrategies      map[string]bool
	priorityCandidates    []string
	bestPartialStrategy   string
	bestPartialScore      strategyScore
}

func (c *runtimeCoordinator) now() time.Time {
	if c.nodeOptions != nil && c.nodeOptions.Now != nil {
		return c.nodeOptions.Now()
	}
	return time.Now()
}

func (c *runtimeCoordinator) wait(ctx context.Context, d time.Duration) error {
	if c.nodeOptions != nil && c.nodeOptions.Wait != nil {
		return c.nodeOptions.Wait(ctx, d)
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

func (c *runtimeCoordinator) publishNodes(epoch ...uint64) {
	snapshots := make([]NodeSnapshot, 0, len(c.nodeOrder))
	for _, id := range c.nodeOrder {
		n := c.nodes[id]
		snapshots = append(snapshots, NodeSnapshot{
			ID:       id,
			Name:     n.plan.Name,
			State:    n.observed,
			Awake:    n.awake,
			Verified: n.cache.Verified,
			Pending:  n.pending,
		})
	}
	c.mu.Lock()
	if len(epoch) > 0 && c.epoch != epoch[0] {
		c.mu.Unlock()
		return
	}
	if !reflect.DeepEqual(c.nodeSnapshot, snapshots) {
		c.nodeSnapshot = snapshots
		c.publishLocked()
	}
	c.mu.Unlock()
}

func (c *runtimeCoordinator) persistedNodes() map[string]NodePersisted {
	out := map[string]NodePersisted{}
	for id, n := range c.nodes {
		out[id] = NodePersisted{Awake: n.awake}
	}
	return out
}

func (c *runtimeCoordinator) hasHeavyNodes() bool {
	for _, id := range c.nodeOrder {
		if isDemandManaged(c.nodes[id].plan) {
			return true
		}
	}
	return false
}

func (c *runtimeCoordinator) resetHeavyBackoff() {
	for _, id := range c.nodeOrder {
		n := c.nodes[id]
		if isDemandManaged(n.plan) {
			n.wakeFailures = 0
			n.retryUntil = time.Time{}
		}
	}
	c.nextDemandCheck = c.now()
	c.signalNodeLoop()
}

func (c *runtimeCoordinator) prepareNodes(ctx context.Context, plan *RuntimePlan) error {
	var data struct {
		Nodes    []NodePlan        `json:"nodes"`
		Selected map[string]string `json:"selected-map"`
	}
	if err := json.Unmarshal(plan.Payload(), &data); err != nil {
		return err
	}
	c.nodesDigest = ""
	c.nodes = map[string]*nodeRuntime{}
	c.nodeOrder = nil
	c.nodeSelected = maps.Clone(data.Selected)
	c.nextDemandCheck = c.now()
	c.mu.Lock()
	c.nodesGeneration = plan.Generation()
	c.mu.Unlock()
	for _, node := range data.Nodes {
		if _, duplicate := c.nodes[node.ID]; duplicate {
			return errors.New("duplicate external node identity")
		}
		n := &nodeRuntime{plan: node.Clone(), observed: "stopped"}
		if isDemandManaged(node) {
			n.awake = false
			n.observed = "sleeping"
		} else {
			n.awake = true
		}
		if node.Type == "byedpi" {
			var config autoOptions
			raw := node.Files["built-in-proxies/byedpi/"+node.ID+"/config.json"]
			if json.Unmarshal([]byte(raw), &config) != nil {
				return errors.New("invalid compiled ByeDPI options")
			}
			if config.Mode == "auto" {
				if len(config.Strategies) == 0 || config.Selection.Concurrency < 1 || config.Selection.Concurrency > 16 || config.Test.Timeout < 1 || config.Test.Timeout > 60 {
					return errors.New("invalid auto-selection limits")
				}
				n.auto = &config
			} else {
				n.strategy = config.Args
			}
		}
		if err := c.nodeOptions.Adapter.Prepare(ctx, node.Clone()); err != nil {
			return err
		}
		c.nodes[node.ID] = n
		c.nodeOrder = append(c.nodeOrder, node.ID)
	}
	c.publishNodes()
	if err := ctx.Err(); err != nil {
		return err
	}
	c.nodesDigest = plan.Digest()
	return nil
}

func (c *runtimeCoordinator) startNodes(ctx context.Context) error {
	// Light nodes (naiveproxy, byedpi) and heavy nodes marked always-on start
	// immediately in parallel so loopback listeners exist before engine.Apply.
	// Demand-managed heavy nodes stay sleeping here and are reconciled against
	// mihomo's live routing graph once the VPN is actually running.
	workers, startCtx := errgroup.WithContext(ctx)
	workers.SetLimit(4)
	for _, id := range c.nodeOrder {
		n := c.nodes[id]
		if isDemandManaged(n.plan) {
			n.awake = false
			n.observed = "sleeping"
			continue
		}
		workers.Go(func() error {
			if n.auto != nil {
				if err := c.selectForeground(startCtx, n); err != nil {
					return err
				}
			}
			return c.launchLightNode(startCtx, n)
		})
	}
	err := workers.Wait()
	c.publishNodes()
	return err
}

// A failed light node is still selectable, just like an unreachable remote
// proxy. Its failure must not roll back healthy nodes or the user's selection.
func (c *runtimeCoordinator) launchLightNode(ctx context.Context, n *nodeRuntime) error {
	err := c.launchNode(ctx, n, true)
	if err == nil || ctx.Err() != nil {
		return err
	}
	cleanup, cancel := context.WithTimeout(context.Background(), c.cleanupTimeout)
	defer cancel()
	if stopErr := c.nodeOptions.Adapter.Stop(cleanup, n.plan.ID); stopErr != nil {
		return errors.Join(err, stopErr)
	}
	n.awake = true
	n.observed = "degraded"
	n.nextObservation = c.now().Add(5 * time.Second)
	if diagnostics, ok := c.engine.(RuntimeDiagnostics); ok {
		diagnostics.RuntimeFailure("node.start", err)
	}
	return nil
}

func (c *runtimeCoordinator) launchNode(ctx context.Context, n *nodeRuntime, asynchronous ...bool) (err error) {
	defer func() {
		err = WithFailure(err, "node_start_failed", map[string]any{"node": n.plan.Name})
	}()
	launch := NodeLaunch{Node: n.plan.Clone(), Strategy: n.strategy}
	if n.auto != nil {
		launch.SNI = n.auto.Test.SNI
	}
	if err := c.nodeOptions.Adapter.Start(ctx, launch); err != nil {
		return err
	}
	startup := heavyStartupTimeout(n.plan.Type)
	if !isHeavyNode(n.plan.Type) {
		startup = 30 * time.Second
	}
	async := len(asynchronous) > 0 && asynchronous[0]
	if !async {
		readyCtx, cancel := context.WithTimeout(ctx, startup)
		defer cancel()
		if err := c.waitListening(readyCtx, n.plan); err != nil {
			return err
		}
	}
	now := c.now()
	n.awake = true
	n.startDeadline = now.Add(startup)
	if async {
		n.observed = "starting"
		if isDemandManaged(n.plan) {
			n.nextObservation = now.Add(heavyStartPollInterval)
		} else {
			n.nextObservation = now.Add(time.Second)
		}
	} else {
		n.observed = "running"
		n.restartFailures = 0
		n.retryUntil = time.Time{}
		n.nextObservation = now.Add(30 * time.Second)
	}
	return ctx.Err()
}

type coordinatedTransports struct{ c *runtimeCoordinator }

func (a coordinatedTransports) Prepare(ctx context.Context, p *RuntimePlan) error {
	return a.c.prepareNodes(ctx, p)
}

func (a coordinatedTransports) Start(ctx context.Context, p *RuntimePlan) error {
	// Node definitions come from the last completed Prepare. Never launch
	// another plan's processes, e.g. those left by a superseded install.
	if p == nil || a.c.nodesDigest != p.Digest() {
		return errors.New("external nodes are not prepared for this plan")
	}
	if err := a.c.startNodes(ctx); err != nil {
		return err
	}
	a.c.nodesExecuting = true
	return nil
}

func (a coordinatedTransports) Stop(ctx context.Context) error {
	err := a.c.nodeOptions.Adapter.StopAll(ctx)
	a.c.nodesExecuting = false
	for _, node := range a.c.nodes {
		node.awake = false
		node.pendingProbes = nil
		node.pendingPins = nil
		node.pendingExplicit = false
		node.timeIdle = time.Time{}
		node.observed = "stopped"
		if err != nil {
			node.observed = "unknown"
		}
	}
	a.c.publishNodes()
	return err
}

func (a coordinatedTransports) Observe(ctx context.Context) (Observation, error) {
	if !a.c.nodesExecuting {
		return Observation{State: "stopped"}, nil
	}
	a.c.mu.Lock()
	running := a.c.document.Applied != nil && a.c.document.Applied.Running
	a.c.mu.Unlock()
	for _, node := range a.c.nodes {
		if !node.awake {
			continue
		}
		observation, err := a.c.nodeOptions.Adapter.Observe(ctx, node.plan.ID)
		if (running || node.observed == "degraded") && ctx.Err() == nil {
			// The coordinator's node loop retries light processes and cascades
			// heavy processes. Observing an exited process is not failure of the
			// entire runtime.
			continue
		}
		if err != nil {
			return Observation{}, err
		}
		if observation.State != "running" {
			return observation, nil
		}
	}
	return Observation{State: "running"}, nil
}
