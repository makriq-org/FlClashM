package backend

import (
	"context"
	"maps"
)

// NodePlan contains compiler-owned data only. Executable locations, file
// descriptors, physical DNS and permissions come from the trusted host.
type NodePlan struct {
	ID       string            `json:"nodeId"`
	Type     string            `json:"type"`
	Name     string            `json:"name"`
	Host     string            `json:"host"`
	Port     int               `json:"port"`
	UDP      bool              `json:"udp"`
	AlwaysOn bool              `json:"alwaysOn,omitempty"`
	Files    map[string]string `json:"files"`
	Metadata map[string]string `json:"metadata"`
}

// StrategyProbe configures internal ByeDPI strategy verification probes.
type StrategyProbe struct {
	URLs            []string
	Timeout         int64
	Requests        int
	Concurrency     int
	MinSuccessRatio float64
	Resolver        string
	Resolvers       []string
	Strategy        string
	DirectOK        map[string]bool
	DirectBlocked   map[string]bool
}

type NodeLaunch struct {
	Node     NodePlan
	Strategy string // ByeDPI only; already validated by the compiler.
	SNI      string
	Probe    bool
	Port     int // Probe listener allocated by the host, zero uses the compiled port.
}

type NodeProbe struct {
	ID             string
	Host           string
	Port           int
	URL, Resolver  string
	Resolvers      []string
	Username       string
	Password       string
	RequireSuccess bool
}

// GroupProbe identifies a mihomo URLTest that should be refreshed after a heavy
// node's local listener becomes ready.
type GroupProbe struct {
	Proxy          string
	TestURL        string
	ExpectedStatus string
}

// RoutingGroup is an in-memory snapshot of one mihomo proxy group.
type RoutingGroup struct {
	Type           string          // "selector", "fallback", "url-test", "load-balance"
	Members        []string        // effective member names in evaluation order
	Now            string          // current active member reported by mihomo
	Fixed          string          // explicitly pinned member for fallback/url-test
	TestURL        string          // health-check URL of the group
	ExpectedStatus string          // expected HTTP status ranges of the group
	Alive          map[string]bool // member name -> member.AliveForTestUrl(TestURL)
}

// RoutingGraph is a read-only RAM snapshot of mihomo's active routing state.
type RoutingGraph struct {
	Mode          string                  // "rule", "global", "direct"
	Roots         []string                // active targets for current mode
	Groups        map[string]RoutingGroup // group name -> group state
	DialerProxies map[string]string       // proxy name -> dialer-proxy name
}

// NodeAdapter implements external-process mechanisms. It makes no decisions
// about strategy selection, retries, sleep, wake, cancellation or rollback.
// Stop fences a prior Start for the same node; StopAll fences every process.
type NodeAdapter interface {
	Prepare(context.Context, NodePlan) error
	Start(context.Context, NodeLaunch) error
	Stop(context.Context, string) error
	StopAll(context.Context) error
	Observe(context.Context, string) (Observation, error)
	Listening(context.Context, NodePlan) (bool, error)
	AllocatePort(context.Context) (int, error)
	Probe(context.Context, NodeProbe) (bool, error)
}

// RuntimeInspection is a read-only engine/platform view used by coordinator
// policy, plus targeted mihomo health-check triggers. Failure to observe
// activity must never count as proof of idleness.
type RuntimeInspection interface {
	HasNetwork(context.Context) (bool, error)
	RoutingGraph(context.Context) (RoutingGraph, error)
	Connections(context.Context) ([][]string, error)
	NetworkScope(context.Context) (string, error)
	ProbeProxy(context.Context, string, GroupProbe) (bool, error)
	RefreshFallbackGroups(context.Context, []string) error
}

// GroupPinner may optionally be implemented by RuntimeInspection to restore a
// user-pinned member on a fallback group after its sleeping heavy node wakes.
type GroupPinner interface {
	PinGroup(context.Context, string, string) error
}

// GroupSelectionsInspector may optionally be implemented by RuntimeInspection
// to read only the active member of named groups without building a full
// RoutingGraph (rules, alive probes, JSON marshaling).
type GroupSelectionsInspector interface {
	GroupSelections(context.Context, []string) (map[string]string, error)
}

// ProbePreResolver may optionally be implemented by NodeAdapter to warm the
// DNS cache outside strategy probe timeouts and run direct baseline probes.
type ProbePreResolver interface {
	PreResolve(context.Context, []string, []string)
	ProbeDirect(context.Context, NodeProbe) (bool, error)
}

func (p NodePlan) Clone() NodePlan {
	out := p
	out.Files = maps.Clone(p.Files)
	out.Metadata = maps.Clone(p.Metadata)
	return out
}
