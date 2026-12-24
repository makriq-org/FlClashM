package main

import (
	"context"
	"encoding/json"
	"errors"
	"sync"
	"sync/atomic"
)

type mockConcordHandler func(method string, params json.RawMessage, session *mockConcordSession) (any, error)

type mockConcordDriver struct {
	mu           sync.Mutex
	started      bool
	platformHost *concordPlatformCallbacks
	adoptedFDs   []int
	handler      mockConcordHandler
	sessions     []*mockConcordSession
	calls        []string
	nextSub      atomic.Uint64
}

func newMockConcordDriver(handler mockConcordHandler) *mockConcordDriver {
	return &mockConcordDriver{handler: handler}
}

func (d *mockConcordDriver) Start() error {
	d.mu.Lock()
	d.started = true
	d.mu.Unlock()
	return nil
}

func (d *mockConcordDriver) SetPlatformHost(host *concordPlatformCallbacks) error {
	d.mu.Lock()
	d.platformHost = host
	d.mu.Unlock()
	return nil
}

func (d *mockConcordDriver) AdoptFD(fd int) (uint64, error) {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.adoptedFDs = append(d.adoptedFDs, fd)
	return uint64(len(d.adoptedFDs)), nil
}

func (d *mockConcordDriver) Open(deliver func([]byte) bool, release func()) (concordSession, error) {
	s := &mockConcordSession{
		driver:  d,
		deliver: deliver,
		release: release,
		subs:    map[string]uint64{},
		credits: map[uint64]int{},
	}
	d.mu.Lock()
	d.sessions = append(d.sessions, s)
	d.mu.Unlock()
	return s, nil
}

func (d *mockConcordDriver) recordedCalls() []string {
	d.mu.Lock()
	defer d.mu.Unlock()
	return append([]string(nil), d.calls...)
}

type mockConcordSession struct {
	driver  *mockConcordDriver
	deliver func([]byte) bool
	release func()
	closed  atomic.Bool

	mu        sync.Mutex
	subs      map[string]uint64
	credits   map[uint64]int
	cancelled []uint64
}

func (s *mockConcordSession) Send(data []byte) error {
	if s.closed.Load() {
		return errors.New("session closed")
	}
	var req struct {
		ID     *uint64         `json:"id,omitempty"`
		Method string          `json:"method"`
		Params json.RawMessage `json:"params"`
	}
	if err := json.Unmarshal(data, &req); err != nil {
		return err
	}
	s.driver.mu.Lock()
	s.driver.calls = append(s.driver.calls, req.Method)
	handler := s.driver.handler
	s.driver.mu.Unlock()

	switch req.Method {
	case "$/credit":
		var p struct {
			Sub uint64 `json:"sub"`
			N   int    `json:"n"`
		}
		if json.Unmarshal(req.Params, &p) == nil {
			s.mu.Lock()
			s.credits[p.Sub] += p.N
			s.mu.Unlock()
		}
		return nil
	case "$/cancel":
		var p struct {
			ID uint64 `json:"id"`
		}
		if json.Unmarshal(req.Params, &p) == nil {
			s.mu.Lock()
			s.cancelled = append(s.cancelled, p.ID)
			s.mu.Unlock()
		}
		return nil
	}

	if req.ID == nil {
		return nil
	}
	id := *req.ID

	go func() {
		var result any
		var err error
		if handler != nil {
			result, err = handler(req.Method, req.Params, s)
		}
		if result == nil && err == nil {
			result, err = defaultMockConcordReply(req.Method, req.Params, s)
		}
		if err != nil {
			reply, _ := json.Marshal(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"error": map[string]any{
					"code":    -32000,
					"message": err.Error(),
				},
			})
			if !s.closed.Load() {
				s.deliver(reply)
			}
			return
		}
		reply, _ := json.Marshal(map[string]any{
			"jsonrpc": "2.0",
			"id":      id,
			"result":  result,
		})
		if !s.closed.Load() {
			s.deliver(reply)
		}
	}()
	return nil
}

func (s *mockConcordSession) emitEvent(sub uint64, seq uint64, events []any, resync bool) {
	if s.closed.Load() {
		return
	}
	params := map[string]any{
		"sub":  sub,
		"seq":  seq,
		"data": events,
	}
	if resync {
		params["resync"] = true
	}
	frame, _ := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"method":  "$/event",
		"params":  params,
	})
	s.deliver(frame)
}

func (s *mockConcordSession) subFor(method string) uint64 {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.subs[method]
}

func (s *mockConcordSession) Close() {
	if s.closed.CompareAndSwap(false, true) && s.release != nil {
		s.release()
	}
}

func defaultMockConcordReply(method string, params json.RawMessage, s *mockConcordSession) (any, error) {
	switch method {
	case "core.hello":
		return map[string]any{
			"protocol": 1,
			"server": map[string]string{
				"implementation": "concord",
				"version":        "0.1.1+mock",
				"build":          "test",
			},
		}, nil
	case "core.init", "config.apply", "config.patch", "engine.start", "engine.stop",
		"tun.start", "tun.stop", "connection.close", "network.reset", "network.update",
		"dns.clearCache", "dns.flushFakeIp", "traffic.reset", "core.releaseMemory",
		"proxy.select", "provider.update", "provider.sideLoad", "provider.healthCheck", "geo.update":
		return map[string]any{}, nil
	case "traffic.watch":
		sub := s.driver.nextSub.Add(1)
		var p struct {
			OnlyProxy bool `json:"onlyProxy"`
		}
		_ = json.Unmarshal(params, &p)
		key := "traffic.watch:all"
		if p.OnlyProxy {
			key = "traffic.watch:proxy"
		}
		s.mu.Lock()
		s.subs[key] = sub
		s.mu.Unlock()
		return map[string]any{
			"sub":      sub,
			"snapshot": map[string]int64{"up": 0, "down": 0, "totalUp": 0, "totalDown": 0},
		}, nil
	case "connection.watch":
		sub := s.driver.nextSub.Add(1)
		s.mu.Lock()
		s.subs[method] = sub
		s.mu.Unlock()
		return map[string]any{
			"sub":      sub,
			"snapshot": map[string]any{"connections": []any{}},
		}, nil
	case "events.watch", "log.watch", "dns.watch":
		sub := s.driver.nextSub.Add(1)
		s.mu.Lock()
		s.subs[method] = sub
		s.mu.Unlock()
		return map[string]any{"sub": sub}, nil
	case "engine.state":
		sub := s.driver.nextSub.Add(1)
		s.mu.Lock()
		s.subs[method] = sub
		s.mu.Unlock()
		return map[string]any{
			"sub":      sub,
			"snapshot": map[string]any{"state": "initialized", "faults": []any{}},
		}, nil
	case "proxy.groups":
		return map[string]any{"order": []string{}, "groups": []any{}, "nodes": []any{}}, nil
	case "proxy.states":
		return map[string]any{"proxies": []any{}}, nil
	case "provider.list":
		return map[string]any{"providers": []any{}}, nil
	case "rule.list":
		return map[string]any{"rules": []any{}}, nil
	case "core.stats":
		return map[string]any{"rss": 4096}, nil
	default:
		return map[string]any{}, nil
	}
}

func withMockConcord(t interface{ Cleanup(func()); TempDir() string; Fatal(...any) }, handler mockConcordHandler) (*mockConcordDriver, *mockConcordSession) {
	driver := newMockConcordDriver(handler)
	restore := setConcordDriverForTest(driver)
	t.Cleanup(func() {
		engine.Close()
		restore()
	})
	if err := engine.Init(context.Background(), t.TempDir(), 34); err != nil {
		t.Fatal(err)
	}
	driver.mu.Lock()
	sess := driver.sessions[len(driver.sessions)-1]
	driver.mu.Unlock()
	return driver, sess
}
