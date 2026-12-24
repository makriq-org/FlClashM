package main

import (
	"context"
	"net"
	"net/http"
	"sync"
	"testing"
	"time"
)

// testProxy implements engineProxy and engineDialProxy for host unit tests.
type testProxy struct {
	name     string
	kind     string
	members  []engineProxy
	pick     engineProxy
	gate     func(ctx context.Context) error
	dialHook func(ctx context.Context, addr string) (net.Conn, error)

	mu      sync.Mutex
	history []concordDelayRecord
	extra   map[string]concordURLHealth
}

func namedProxy(name string) *testProxy {
	return &testProxy{
		name:  name,
		kind:  "Direct",
		extra: map[string]concordURLHealth{},
	}
}

func (p *testProxy) Name() string           { return p.name }
func (p *testProxy) Type() string           { return p.kind }
func (p *testProxy) Members() []engineProxy { return p.members }
func (p *testProxy) Pick() engineProxy      { return p.pick }

func (p *testProxy) DialProbe(ctx context.Context, address string) (net.Conn, []string, error) {
	if p.gate != nil {
		if err := p.gate(ctx); err != nil {
			return nil, nil, err
		}
	}
	if p.dialHook != nil {
		conn, err := p.dialHook(ctx, address)
		return conn, []string{p.name}, err
	}
	conn, err := (&net.Dialer{}).DialContext(ctx, "tcp", address)
	return conn, []string{p.name}, err
}

func (p *testProxy) URLTest(ctx context.Context, url string, _ string) (uint16, error) {
	if p.gate != nil {
		if err := p.gate(ctx); err != nil {
			return 0, err
		}
	}
	start := time.Now()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return 0, err
	}
	client := &http.Client{
		Transport: &http.Transport{
			DialContext: (&net.Dialer{}).DialContext,
		},
	}
	resp, err := client.Do(req)
	if err != nil {
		return 0, err
	}
	_ = resp.Body.Close()
	ms := time.Since(start).Milliseconds()
	if ms <= 0 {
		ms = 1
	}
	delay := uint16(ms)
	now := time.Now().UnixMilli()
	p.mu.Lock()
	p.history = append(p.history, concordDelayRecord{Time: now, Delay: delay})
	if p.extra == nil {
		p.extra = map[string]concordURLHealth{}
	}
	entry := p.extra[url]
	entry.URL = url
	entry.Alive = true
	entry.History = append(entry.History, concordDelayRecord{Time: now, Delay: delay})
	p.extra[url] = entry
	p.mu.Unlock()
	return delay, nil
}

func (p *testProxy) DelayHistory() []concordDelayRecord {
	p.mu.Lock()
	defer p.mu.Unlock()
	return append([]concordDelayRecord(nil), p.history...)
}

func (p *testProxy) AliveForTestUrl(url string) bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	if entry, ok := p.extra[url]; ok {
		return entry.Alive
	}
	return len(p.history) > 0 && p.history[len(p.history)-1].Delay > 0
}

func blackHoleServer(t *testing.T) net.Addr {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	var connections []net.Conn
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			connection, err := listener.Accept()
			if err != nil {
				return
			}
			connections = append(connections, connection)
		}
	}()
	t.Cleanup(func() {
		_ = listener.Close()
		<-done
		for _, connection := range connections {
			_ = connection.Close()
		}
	})
	return listener.Addr()
}
