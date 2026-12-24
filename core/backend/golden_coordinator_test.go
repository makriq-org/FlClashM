package backend

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"
)

type goldenCoordinatorFile struct {
	SchemaVersion int    `json:"schemaVersion"`
	ID            string `json:"id"`
	Description   string `json:"description"`
	Kind          string `json:"kind"`

	// kind = "state_machine"
	Steps []goldenCoordinatorStep `json:"steps,omitempty"`

	// kind = "rollback_matrix"
	InitialInput             json.RawMessage `json:"initialInput,omitempty"`
	FailingInput             json.RawMessage `json:"failingInput,omitempty"`
	FailureSteps             []string        `json:"failureSteps,omitempty"`
	ExpectAfterFailure       *goldenRollback `json:"expectAfterFailure,omitempty"`
	ExpectAfterReopenRecover *goldenRecovery `json:"expectAfterReopenRecover,omitempty"`

	// kind = "node_demand"
	Vectors []goldenNodeDemandVector `json:"vectors,omitempty"`

	// kind = "platform_events"
	NetworkScenario              []goldenPlatformAction `json:"networkScenario,omitempty"`
	ServiceAndRevocationScenario []goldenPlatformAction `json:"serviceAndRevocationScenario,omitempty"`
}

type goldenCoordinatorStep struct {
	Action              string                `json:"action"`
	APIVersion          int                   `json:"apiVersion,omitempty"`
	OperationID         string                `json:"operationId,omitempty"`
	Method              string                `json:"method,omitempty"`
	Input               json.RawMessage       `json:"input,omitempty"`
	InputRaw            string                `json:"inputRaw,omitempty"`
	Step                string                `json:"step,omitempty"`
	As                  string                `json:"as,omitempty"`
	Ref                 string                `json:"ref,omitempty"`
	Equals              json.RawMessage       `json:"equals,omitempty"`
	ExpectNewInstanceID bool                  `json:"expectNewInstanceId,omitempty"`
	ExpectCancelled     *bool                 `json:"expectCancelled,omitempty"`
	ExpectErrorContains string                `json:"expectErrorContains,omitempty"`
	ExpectReceipt       *goldenCoordReceipt   `json:"expectReceipt,omitempty"`
	Expect              *goldenCoordSnapCheck `json:"expect,omitempty"`
}

type goldenCoordReceipt struct {
	Status    string `json:"status,omitempty"`
	ErrorCode string `json:"errorCode,omitempty"`
}

type goldenCoordSnapCheck struct {
	DesiredRunning      *bool   `json:"desiredRunning,omitempty"`
	AppliedRunning      *bool   `json:"appliedRunning,omitempty"`
	ObservedState       string  `json:"observedState,omitempty"`
	AppliedGenerationGt *uint64 `json:"appliedGenerationGt,omitempty"`
	StartedAtGt         *int64  `json:"startedAtGt,omitempty"`
}

type goldenRollback struct {
	ObservedState     string          `json:"observedState"`
	AppliedPayload    json.RawMessage `json:"appliedPayload"`
	KeepOldGeneration bool            `json:"keepOldGeneration"`
}

type goldenRecovery struct {
	AppliedInput   json.RawMessage `json:"appliedInput"`
	PendingCleared bool            `json:"pendingCleared"`
}

type goldenNodeDemandVector struct {
	Name         string                        `json:"name"`
	Graph        goldenRoutingGraphWire        `json:"graph"`
	SelectedMap  map[string]string             `json:"selectedMap,omitempty"`
	Heavy        map[string]goldenHeavyWire    `json:"heavy"`
	FallbackAuto bool                          `json:"fallbackAuto"`
	ExpectDemand map[string]goldenDemandExpect `json:"expectDemand"`
}

type goldenRoutingGraphWire struct {
	Mode          string                          `json:"mode"`
	Roots         []string                        `json:"roots"`
	Groups        map[string]goldenRoutingGrpWire `json:"groups"`
	DialerProxies map[string]string               `json:"dialerProxies,omitempty"`
}

type goldenRoutingGrpWire struct {
	Type           string          `json:"type"`
	Members        []string        `json:"members"`
	Now            string          `json:"now,omitempty"`
	Fixed          string          `json:"fixed,omitempty"`
	TestURL        string          `json:"testUrl,omitempty"`
	ExpectedStatus string          `json:"expectedStatus,omitempty"`
	Alive          map[string]bool `json:"alive,omitempty"`
}

type goldenHeavyWire struct {
	Awake     bool `json:"awake"`
	Running   bool `json:"running"`
	Starting  bool `json:"starting"`
	InBackoff bool `json:"inBackoff"`
}

type goldenDemandExpect struct {
	Needed   bool              `json:"needed"`
	Explicit bool              `json:"explicit"`
	Probes   []goldenProbeWire `json:"probes,omitempty"`
	Pins     map[string]string `json:"pins,omitempty"`
}

type goldenProbeWire struct {
	Proxy          string `json:"proxy"`
	TestURL        string `json:"testUrl"`
	ExpectedStatus string `json:"expectedStatus,omitempty"`
}

type goldenPlatformAction struct {
	Action      string                `json:"action"`
	OperationID string                `json:"operationId,omitempty"`
	Input       json.RawMessage       `json:"input,omitempty"`
	Event       *PlatformEvent        `json:"event,omitempty"`
	Counts      map[string]int        `json:"counts,omitempty"`
	Seconds     int64                 `json:"seconds,omitempty"`
	Revoked     bool                  `json:"revoked,omitempty"`
	Expect      *goldenCoordSnapCheck `json:"expect,omitempty"`
}

func TestGoldenCoordinatorSuite(t *testing.T) {
	dir := filepath.Join("..", "..", "spec", "golden", "coordinator")
	entries, err := filepath.Glob(filepath.Join(dir, "*.json"))
	if err != nil {
		t.Fatalf("glob golden coordinator fixtures: %v", err)
	}
	sort.Strings(entries)
	if len(entries) < 6 {
		t.Fatalf("expected at least 6 golden coordinator fixtures, got %d", len(entries))
	}

	seenIDs := map[string]bool{}
	for _, path := range entries {
		raw, err := os.ReadFile(path)
		if err != nil {
			t.Fatalf("read %s: %v", path, err)
		}
		var fixture goldenCoordinatorFile
		if err := json.Unmarshal(raw, &fixture); err != nil {
			t.Fatalf("decode %s: %v", path, err)
		}
		if fixture.SchemaVersion != 1 {
			t.Fatalf("%s: unsupported schemaVersion %d", path, fixture.SchemaVersion)
		}
		if fixture.ID == "" || seenIDs[fixture.ID] {
			t.Fatalf("%s: missing or duplicate fixture id %q", path, fixture.ID)
		}
		seenIDs[fixture.ID] = true

		t.Run(fixture.ID, func(t *testing.T) {
			switch fixture.Kind {
			case "state_machine":
				runGoldenStateMachine(t, fixture)
			case "rollback_matrix":
				runGoldenRollbackMatrix(t, fixture)
			case "node_demand":
				runGoldenNodeDemand(t, fixture)
			case "platform_events":
				runGoldenPlatformEvents(t, fixture)
			default:
				t.Fatalf("unknown coordinator fixture kind %q", fixture.Kind)
			}
		})
	}
}

func runGoldenStateMachine(t *testing.T, fixture goldenCoordinatorFile) {
	t.Helper()
	store := newStore(t)
	h := newHost()
	b, err := Open(store, h, hostEngine{h}, hostTransports{h}, hostPlatform{h})
	if err != nil {
		t.Fatal(err)
	}
	var releaseOnce *sync.Once
	var releaseCh chan struct{}
	releaseActiveBlock := func() {
		if releaseOnce != nil && releaseCh != nil {
			ch := releaseCh
			releaseOnce.Do(func() {
				close(ch)
			})
		}
	}
	defer func() {
		releaseActiveBlock()
		if b != nil {
			_ = b.Close()
		}
	}()

	compileCounts := map[string]int{}
	callCounts := map[string]int{}

	stepInput := func(s goldenCoordinatorStep) Input {
		if s.InputRaw != "" {
			return Input(s.InputRaw)
		}
		return Input(s.Input)
	}

	for idx, step := range fixture.Steps {
		apiVer := step.APIVersion
		if apiVer == 0 {
			apiVer = APIVersion
		}
		switch step.Action {
		case "submitAndAwait":
			if _, err := b.Submit(Request{APIVersion: apiVer, OperationID: step.OperationID, Method: step.Method, Input: stepInput(step)}); err != nil {
				t.Fatalf("step %d Submit: %v", idx, err)
			}
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			r, err := b.Await(ctx, step.OperationID)
			cancel()
			if step.ExpectReceipt != nil && step.ExpectReceipt.Status == "succeeded" && err != nil {
				t.Fatalf("step %d Await: %v (receipt=%+v)", idx, err, r)
			}
			assertCoordReceipt(t, idx, r, step.ExpectReceipt)

		case "submit":
			r, err := b.Submit(Request{APIVersion: apiVer, OperationID: step.OperationID, Method: step.Method, Input: stepInput(step)})
			if err != nil {
				t.Fatalf("step %d Submit: %v", idx, err)
			}
			assertCoordReceipt(t, idx, r, step.ExpectReceipt)

		case "submitExpectError":
			_, err := b.Submit(Request{APIVersion: apiVer, OperationID: step.OperationID, Method: step.Method, Input: stepInput(step)})
			if err == nil {
				t.Fatalf("step %d expected submit error, got nil", idx)
			}
			if step.ExpectErrorContains != "" && !strings.Contains(strings.ToLower(err.Error()), strings.ToLower(step.ExpectErrorContains)) {
				t.Fatalf("step %d error %q does not contain %q", idx, err.Error(), step.ExpectErrorContains)
			}

		case "await":
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			r, _ := b.Await(ctx, step.OperationID)
			cancel()
			assertCoordReceipt(t, idx, r, step.ExpectReceipt)

		case "cancel":
			got := b.Cancel(step.OperationID)
			if step.ExpectCancelled != nil && got != *step.ExpectCancelled {
				t.Fatalf("step %d Cancel(%s) = %v, want %v", idx, step.OperationID, got, *step.ExpectCancelled)
			}

		case "armBlock":
			releaseActiveBlock()
			ch := make(chan struct{})
			releaseCh = ch
			releaseOnce = &sync.Once{}
			h.mu.Lock()
			h.block = step.Step
			h.entered = make(chan struct{})
			h.release = ch
			h.mu.Unlock()

		case "waitBlockEntered":
			select {
			case <-h.entered:
			case <-time.After(5 * time.Second):
				t.Fatalf("step %d timed out waiting for block entry", idx)
			}

		case "releaseBlock":
			releaseActiveBlock()

		case "recordCompileCount":
			h.mu.Lock()
			compileCounts[step.As] = h.compiles
			h.mu.Unlock()

		case "assertCompileCountEquals":
			h.mu.Lock()
			got := h.compiles
			h.mu.Unlock()
			if got != compileCounts[step.Ref] {
				t.Fatalf("step %d compiles = %d, want %d", idx, got, compileCounts[step.Ref])
			}

		case "recordCallCount":
			h.mu.Lock()
			callCounts[step.As] = len(h.calls)
			h.mu.Unlock()

		case "assertCallCountEquals":
			h.mu.Lock()
			got := len(h.calls)
			h.mu.Unlock()
			if got != callCounts[step.Ref] {
				t.Fatalf("step %d calls = %d, want %d", idx, got, callCounts[step.Ref])
			}

		case "assertSnapshot":
			assertCoordSnapshot(t, idx, b.Snapshot(), step.Expect)

		case "assertAppliedPayload":
			h.mu.Lock()
			payload := string(h.applied)
			h.mu.Unlock()
			var gotVal, wantVal any
			if json.Unmarshal([]byte(payload), &gotVal) != nil || json.Unmarshal(step.Equals, &wantVal) != nil || !reflect.DeepEqual(gotVal, wantVal) {
				t.Fatalf("step %d applied payload = %s, want %s", idx, payload, string(step.Equals))
			}

		case "reopen":
			prevID := b.Snapshot().InstanceID
			releaseActiveBlock()
			releaseCh = nil
			releaseOnce = nil
			if err := b.Close(); err != nil {
				t.Fatalf("step %d close: %v", idx, err)
			}
			h = newHost()
			b, err = Open(store, h, hostEngine{h}, hostTransports{h}, hostPlatform{h})
			if err != nil {
				t.Fatalf("step %d reopen: %v", idx, err)
			}
			if step.ExpectNewInstanceID && b.Snapshot().InstanceID == prevID {
				t.Fatalf("step %d reopened backend reused instanceId %q", idx, prevID)
			}

		default:
			t.Fatalf("step %d: unknown action %q", idx, step.Action)
		}
	}
}

func runGoldenRollbackMatrix(t *testing.T, fixture goldenCoordinatorFile) {
	t.Helper()
	for _, failStep := range fixture.FailureSteps {
		t.Run(failStep, func(t *testing.T) {
			store := newStore(t)
			h := newHost()
			b := openHost(t, store, h)
			run(t, b, "configure", "apply", string(fixture.InitialInput))
			run(t, b, "start", "start", "")
			oldGen := b.Snapshot().AppliedGeneration

			h.mu.Lock()
			h.fail = failStep
			h.mu.Unlock()
			expectFailure(t, b, "switch", "apply", string(fixture.FailingInput))

			s := b.Snapshot()
			if fixture.ExpectAfterFailure.KeepOldGeneration && s.AppliedGeneration != oldGen {
				t.Fatalf("appliedGeneration = %d, want %d", s.AppliedGeneration, oldGen)
			}
			if s.Observed.State != fixture.ExpectAfterFailure.ObservedState {
				t.Fatalf("observed = %q, want %q", s.Observed.State, fixture.ExpectAfterFailure.ObservedState)
			}
			h.mu.Lock()
			payload := string(h.applied)
			h.mu.Unlock()
			var gotP, wantP any
			if json.Unmarshal([]byte(payload), &gotP) != nil || json.Unmarshal(fixture.ExpectAfterFailure.AppliedPayload, &wantP) != nil || !reflect.DeepEqual(gotP, wantP) {
				t.Fatalf("applied payload = %s, want %s", payload, string(fixture.ExpectAfterFailure.AppliedPayload))
			}

			_ = b.Close()
			reopened := openHost(t, store, newHost())
			run(t, reopened, "recovery", "recover", "")
			doc, err := store.Load()
			if err != nil {
				t.Fatal(err)
			}
			if fixture.ExpectAfterReopenRecover.PendingCleared && doc.Pending != nil {
				t.Fatalf("expected pending cleared after recovery, got %+v", doc.Pending)
			}
			var gotIn, wantIn any
			if json.Unmarshal(doc.Applied.Input, &gotIn) != nil || json.Unmarshal(fixture.ExpectAfterReopenRecover.AppliedInput, &wantIn) != nil || !reflect.DeepEqual(gotIn, wantIn) {
				t.Fatalf("recovered applied input = %s, want %s", string(doc.Applied.Input), string(fixture.ExpectAfterReopenRecover.AppliedInput))
			}
		})
	}
}

func runGoldenNodeDemand(t *testing.T, fixture goldenCoordinatorFile) {
	t.Helper()
	for _, vec := range fixture.Vectors {
		t.Run(vec.Name, func(t *testing.T) {
			graph := RoutingGraph{
				Mode:          vec.Graph.Mode,
				Roots:         vec.Graph.Roots,
				Groups:        make(map[string]RoutingGroup, len(vec.Graph.Groups)),
				DialerProxies: vec.Graph.DialerProxies,
			}
			for name, g := range vec.Graph.Groups {
				graph.Groups[name] = RoutingGroup{
					Type:           g.Type,
					Members:        g.Members,
					Now:            g.Now,
					Fixed:          g.Fixed,
					TestURL:        g.TestURL,
					ExpectedStatus: g.ExpectedStatus,
					Alive:          g.Alive,
				}
			}
			heavy := make(map[string]HeavyNodeState, len(vec.Heavy))
			for name, st := range vec.Heavy {
				heavy[name] = HeavyNodeState{
					Awake:     st.Awake,
					Running:   st.Running,
					Starting:  st.Starting,
					InBackoff: st.InBackoff,
				}
			}
			got := ComputeNodeDemand(graph, vec.SelectedMap, heavy, vec.FallbackAuto)
			if len(got) != len(vec.ExpectDemand) {
				t.Fatalf("demand count = %d (%+v), want %d (%+v)", len(got), got, len(vec.ExpectDemand), vec.ExpectDemand)
			}
			for name, want := range vec.ExpectDemand {
				actual, exists := got[name]
				if !exists {
					t.Fatalf("missing demand for %q (got: %+v)", name, got)
				}
				if actual.Needed != want.Needed || actual.Explicit != want.Explicit {
					t.Fatalf("demand[%q] needed/explicit = (%v,%v), want (%v,%v)", name, actual.Needed, actual.Explicit, want.Needed, want.Explicit)
				}
				wantProbes := make([]GroupProbe, len(want.Probes))
				for i, p := range want.Probes {
					wantProbes[i] = GroupProbe{Proxy: p.Proxy, TestURL: p.TestURL, ExpectedStatus: p.ExpectedStatus}
				}
				gotProbes := actual.Probes
				if gotProbes == nil {
					gotProbes = []GroupProbe{}
				}
				if !reflect.DeepEqual(gotProbes, wantProbes) {
					t.Fatalf("demand[%q].Probes = %+v, want %+v", name, actual.Probes, wantProbes)
				}
				gotPins := actual.Pins
				if gotPins == nil {
					gotPins = map[string]string{}
				}
				wantPins := want.Pins
				if wantPins == nil {
					wantPins = map[string]string{}
				}
				if !reflect.DeepEqual(gotPins, wantPins) {
					t.Fatalf("demand[%q].Pins = %+v, want %+v", name, actual.Pins, want.Pins)
				}
			}
		})
	}
}

func runGoldenPlatformEvents(t *testing.T, fixture goldenCoordinatorFile) {
	t.Helper()

	t.Run("network_screen_doze_policy", func(t *testing.T) {
		h := newHost()
		nodes := newNodeHost()
		b, err := Open(newStore(t), h, policyHostEngine{commandHostEngine{hostEngine{h}}}, nil, hostPlatform{h}, NodeOptions{
			Adapter: nodes, Inspection: nodes, Cache: nodes, ABI: "host", Now: nodes.now, ManualTicks: true,
		})
		if err != nil {
			t.Fatal(err)
		}
		defer b.Close()

		count := func(name string) int {
			h.mu.Lock()
			defer h.mu.Unlock()
			n := 0
			for _, c := range h.calls {
				if c == name {
					n++
				}
			}
			return n
		}

		for idx, step := range fixture.NetworkScenario {
			switch step.Action {
			case "connect":
				run(t, b, step.OperationID, "connect", string(step.Input))
			case "stop":
				run(t, b, step.OperationID, "stop", "")
			case "platformEvent":
				raw, _ := json.Marshal(step.Event)
				if _, err := b.SubmitEngineCommand(step.OperationID, EngineCommand{Method: "platform.event", Params: raw}); err != nil {
					t.Fatalf("step %d SubmitEngineCommand: %v", idx, err)
				}
				if _, err := b.Await(context.Background(), step.OperationID); err != nil {
					t.Fatalf("step %d Await: %v", idx, err)
				}
			case "platformTick":
				if _, err := b.SubmitEngineCommand(step.OperationID, EngineCommand{Method: "platform.tick"}); err != nil {
					t.Fatalf("step %d platform.tick: %v", idx, err)
				}
				if _, err := b.Await(context.Background(), step.OperationID); err != nil {
					t.Fatalf("step %d Await tick: %v", idx, err)
				}
			case "advanceSeconds":
				nodes.advance(time.Duration(step.Seconds) * time.Second)
			case "assertCallCounts":
				for name, want := range step.Counts {
					if got := count(name); got != want {
						t.Fatalf("step %d call %q count = %d, want %d", idx, name, got, want)
					}
				}
			case "assertSnapshot":
				assertCoordSnapshot(t, idx, b.Snapshot(), step.Expect)
			default:
				t.Fatalf("step %d unknown action %q", idx, step.Action)
			}
		}
	})

	t.Run("service_loss_and_vpn_revocation", func(t *testing.T) {
		store := newStore(t)
		h := newHost()
		platform := permissionPlatform{hostPlatform{h}, true}
		b, err := Open(store, h, policyHostEngine{commandHostEngine{hostEngine{h}}}, hostTransports{h}, platform)
		if err != nil {
			t.Fatal(err)
		}
		defer func() {
			if b != nil {
				_ = b.Close()
			}
		}()

		for idx, step := range fixture.ServiceAndRevocationScenario {
			switch step.Action {
			case "connect":
				run(t, b, step.OperationID, "connect", string(step.Input))
			case "recover":
				run(t, b, step.OperationID, "recover", "")
			case "simulatePlatformDeath":
				h.mu.Lock()
				h.states["platform"] = false
				h.mu.Unlock()
			case "platformLost":
				if err := b.coordinator.platformLost(context.Background(), b, step.OperationID, step.Revoked); err != nil {
					t.Fatalf("step %d platformLost: %v", idx, err)
				}
			case "reopen":
				if err := b.Close(); err != nil {
					t.Fatalf("step %d close: %v", idx, err)
				}
				h = newHost()
				b, err = Open(store, h, hostEngine{h}, hostTransports{h}, hostPlatform{h})
				if err != nil {
					t.Fatalf("step %d reopen: %v", idx, err)
				}
			case "assertSnapshot":
				assertCoordSnapshot(t, idx, b.Snapshot(), step.Expect)
			default:
				t.Fatalf("step %d unknown action %q", idx, step.Action)
			}
		}
	})
}

func assertCoordReceipt(t *testing.T, idx int, r Receipt, check *goldenCoordReceipt) {
	t.Helper()
	if check == nil {
		return
	}
	if check.Status != "" && r.Status != check.Status {
		t.Fatalf("step %d receipt.status = %q, want %q (receipt=%+v)", idx, r.Status, check.Status, r)
	}
	if check.ErrorCode != "" && r.ErrorCode != check.ErrorCode {
		t.Fatalf("step %d receipt.errorCode = %q, want %q (receipt=%+v)", idx, r.ErrorCode, check.ErrorCode, r)
	}
}

func assertCoordSnapshot(t *testing.T, idx int, s Snapshot, check *goldenCoordSnapCheck) {
	t.Helper()
	if check == nil {
		return
	}
	if check.DesiredRunning != nil && s.DesiredRunning != *check.DesiredRunning {
		t.Fatalf("step %d desiredRunning = %v, want %v", idx, s.DesiredRunning, *check.DesiredRunning)
	}
	if check.AppliedRunning != nil && s.AppliedRunning != *check.AppliedRunning {
		t.Fatalf("step %d appliedRunning = %v, want %v", idx, s.AppliedRunning, *check.AppliedRunning)
	}
	if check.ObservedState != "" && s.Observed.State != check.ObservedState {
		t.Fatalf("step %d observed.state = %q, want %q", idx, s.Observed.State, check.ObservedState)
	}
	if check.AppliedGenerationGt != nil && s.AppliedGeneration <= *check.AppliedGenerationGt {
		t.Fatalf("step %d appliedGeneration = %d, want > %d", idx, s.AppliedGeneration, *check.AppliedGenerationGt)
	}
	if check.StartedAtGt != nil && s.StartedAt <= *check.StartedAtGt {
		t.Fatalf("step %d startedAt = %d, want > %d", idx, s.StartedAt, *check.StartedAtGt)
	}
}
