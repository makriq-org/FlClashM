package main

import (
	"context"
	"core/backend"
	"math"
	"strings"
	"time"
)

// Values the UI understands: a positive number is a delay in milliseconds,
// delayTimedOut means the probe ran out of time, and delayFailed means it
// finished without an answer.
const (
	delayTimedOut int32 = -1
	delayFailed   int32 = -2
)

// engineProxy is a minimal abstraction over a named outbound or group used by
// delay tests and unit tests without depending on mihomo.
type engineProxy interface {
	Name() string
	Type() string
	Members() []engineProxy
	Pick() engineProxy
	URLTest(ctx context.Context, url string, expected string) (uint16, error)
}

func delayValue(delay uint16, timedOut bool) int32 {
	switch {
	case delay > 0:
		return int32(delay)
	case timedOut:
		return delayTimedOut
	default:
		return delayFailed
	}
}

// waitForDelaySlot reserves one of the shared test slots within timeout.
func waitForDelaySlot(wait context.Context, timeout time.Duration) bool {
	waiting, cancel := context.WithTimeout(wait, timeout)
	defer cancel()
	return testDelaySem.Acquire(waiting, 1) == nil
}

// measureProxyDelay tests a proxy by name via Concord (or injected test proxies).
func measureProxyDelay(wait context.Context, proxyName, url string, timeout time.Duration) (int32, bool) {
	if p := lookupTestProxy(proxyName); p != nil {
		return testDelay(wait, p, url, timeout, "")
	}
	if !engine.Connected() {
		return delayFailed, true
	}

	// Check if proxyName is a load-balance group so we probe its live members
	// instead of letting a single dead member poison the whole group reading.
	ctx, cancel := context.WithTimeout(wait, 5*time.Second)
	groups, err := engine.ProxyGroups(ctx)
	cancel()
	if err == nil && groups != nil {
		byName := make(map[string]concordGroupInfo, len(groups.Groups))
		for _, g := range groups.Groups {
			byName[g.Name] = g
		}
		if g, ok := byName[proxyName]; ok && strings.EqualFold(g.Type, "LoadBalance") {
			members := collectConcordBalancedMembers(proxyName, byName)
			proxies := make([]engineProxy, 0, len(members))
			for _, name := range members {
				proxies = append(proxies, concordNamedProxy{name: name})
			}
			return testBalancerDelay(wait, proxies, url, timeout, g.ExpectedStatus)
		}
	}

	return testMemberDelay(wait, concordNamedProxy{name: proxyName}, url, timeout, "", false)
}

func collectConcordBalancedMembers(root string, groups map[string]concordGroupInfo) []string {
	asleep := sleepingNodes()
	var out []string
	seen := map[string]bool{}
	var walk func(name string)
	walk = func(name string) {
		if name == "" || seen[name] {
			return
		}
		seen[name] = true
		if g, ok := groups[name]; ok {
			if strings.EqualFold(g.Type, "LoadBalance") {
				for _, m := range g.All {
					walk(m)
				}
				return
			}
			if g.Now != "" {
				walk(g.Now)
				return
			}
		}
		if asleep[name] {
			return
		}
		out = append(out, name)
	}
	walk(root)
	return out
}

type concordNamedProxy struct {
	name string
}

func (p concordNamedProxy) Name() string           { return p.name }
func (p concordNamedProxy) Type() string           { return "Proxy" }
func (p concordNamedProxy) Members() []engineProxy { return nil }
func (p concordNamedProxy) Pick() engineProxy      { return nil }
func (p concordNamedProxy) URLTest(ctx context.Context, url, expected string) (uint16, error) {
	var timeoutMs uint64 = 8000
	if deadline, ok := ctx.Deadline(); ok {
		if d := time.Until(deadline).Milliseconds(); d > 0 {
			timeoutMs = uint64(d)
		}
	}
	res, err := engine.DelayTest(ctx, p.name, url, timeoutMs, expected)
	if err != nil {
		return 0, err
	}
	if res == nil || res.Value <= 0 {
		if res != nil && res.Value == delayTimedOut {
			return 0, context.DeadlineExceeded
		}
		return 0, nil
	}
	if res.Value > math.MaxUint16 {
		return math.MaxUint16, nil
	}
	return uint16(res.Value), nil
}

// testDelay measures one node. A false second value means the test never got a
// slot or the node went to sleep first, which says nothing about the node itself.
func testDelay(
	wait context.Context,
	proxy engineProxy,
	url string,
	timeout time.Duration,
	expected string,
) (int32, bool) {
	if strings.EqualFold(proxy.Type(), "LoadBalance") {
		return testBalancerDelay(wait, balancedNodes(proxy), url, timeout, expected)
	}
	return testMemberDelay(wait, proxy, url, timeout, expected, false)
}

func testMemberDelay(
	wait context.Context,
	proxy engineProxy,
	url string,
	timeout time.Duration,
	expected string,
	member bool,
) (int32, bool) {
	if !waitForDelaySlot(wait, timeout) {
		return 0, false
	}
	defer testDelaySem.Release(1)
	if member && nodeAsleep(proxy.Name()) {
		return 0, false
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	delay, err := proxy.URLTest(ctx, url, expected)
	if err != nil {
		delay = 0
	}
	timedOut := ctx.Err() != nil || err == context.DeadlineExceeded
	return delayValue(delay, timedOut), true
}

type nodeDelay struct {
	value  int32
	tested bool
}

func testBalancerDelay(
	wait context.Context,
	nodes []engineProxy,
	url string,
	timeout time.Duration,
	expected string,
) (int32, bool) {
	if len(nodes) == 0 {
		return 0, false
	}
	wait, answered := context.WithCancel(wait)
	defer answered()
	results := make(chan nodeDelay, len(nodes))
	for _, node := range nodes {
		goDelayTest("balancer delay test", func() {
			var result nodeDelay
			defer func() { results <- result }()
			result.value, result.tested = testMemberDelay(
				wait, node, url, timeout, expected, true,
			)
		})
	}
	value, complete := delayFailed, true
	for range nodes {
		result := <-results
		if result.value > 0 {
			return result.value, true
		}
		complete = complete && result.tested
		value = max(value, result.value)
	}
	return value, complete
}

func balancedNodes(balancer engineProxy) []engineProxy {
	asleep := sleepingNodes()
	var nodes []engineProxy
	seen := map[string]bool{}
	var walk func(proxy engineProxy)
	walk = func(proxy engineProxy) {
		if proxy == nil || seen[proxy.Name()] {
			return
		}
		seen[proxy.Name()] = true
		if strings.EqualFold(proxy.Type(), "LoadBalance") {
			for _, member := range proxy.Members() {
				walk(member)
			}
			return
		}
		if pick := proxy.Pick(); pick != nil {
			walk(pick)
			return
		}
		if asleep[proxy.Name()] {
			return
		}
		nodes = append(nodes, proxy)
	}
	walk(balancer)
	return nodes
}

func sleepingNodes() map[string]bool {
	names := map[string]bool{}
	for _, node := range runtimeNodes() {
		if !node.Awake || node.State == "sleeping" {
			names[node.Name] = true
		}
	}
	return names
}

func nodeAsleep(name string) bool {
	for _, node := range runtimeNodes() {
		if node.Name == name {
			return !node.Awake || node.State == "sleeping"
		}
	}
	return false
}

func nodeNotReady(name string) bool {
	for _, node := range runtimeNodes() {
		if node.Name == name {
			return !node.Awake || node.State == "sleeping" || node.State == "starting"
		}
	}
	return false
}

var runtimeNodes = func() []backend.NodeSnapshot {
	applicationMu.Lock()
	app := applicationBackend
	applicationMu.Unlock()
	if app == nil {
		return nil
	}
	return app.RuntimeSnapshot().Nodes
}

func goDelayTest(name string, run func()) {
	go func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				coreLogErrorf("panic in %s: %v", name, recovered)
			}
		}()
		run()
	}()
}
