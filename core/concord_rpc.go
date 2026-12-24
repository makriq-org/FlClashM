package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"
	"time"
)

var timeZero time.Time

// concordRPCError represents a JSON-RPC 2.0 error returned by Concord.
type concordRPCError struct {
	Code    int             `json:"code"`
	Message string          `json:"message"`
	Data    json.RawMessage `json:"data,omitempty"`
}

func (e *concordRPCError) Error() string {
	if e == nil {
		return ""
	}
	if e.Message != "" {
		return e.Message
	}
	return fmt.Sprintf("concord rpc error %d", e.Code)
}

type concordStreamHandler func(events []json.RawMessage, dropped uint64, resync bool)

type concordSubscription struct {
	client *concordRPC
	reqID  uint64
	subID  uint64
	closed atomic.Bool
}

func (s *concordSubscription) Close() {
	if s == nil || !s.closed.CompareAndSwap(false, true) {
		return
	}
	s.client.unsubscribe(s.reqID, s.subID)
}

type concordPending struct {
	ch         chan concordRawReply
	onSub      concordStreamHandler
	onSnapshot func(json.RawMessage)
}

type concordRawReply struct {
	result json.RawMessage
	err    error
}

// concordRPC multiplexes JSON-RPC 2.0 unary calls and $/event streams over one concordSession.
type concordRPC struct {
	session concordSession

	nextID atomic.Uint64

	pendingMu sync.Mutex
	pending   map[uint64]concordPending

	subsMu sync.RWMutex
	subs   map[uint64]concordStreamHandler

	// Unbounded inbound queue so deliver() never blocks a Concord runtime thread.
	inMu     sync.Mutex
	inQueue  [][]byte
	inNotify chan struct{}

	closed atomic.Bool
	done   chan struct{}
}

func openConcordRPC(driver concordDriver) (*concordRPC, error) {
	if err := driver.Start(); err != nil {
		return nil, err
	}
	client := &concordRPC{
		pending:  make(map[uint64]concordPending),
		subs:     make(map[uint64]concordStreamHandler),
		inNotify: make(chan struct{}, 1),
		done:     make(chan struct{}),
	}
	session, err := driver.Open(client.enqueueFrame, client.onSessionReleased)
	if err != nil {
		return nil, err
	}
	client.session = session
	go client.pump()
	return client, nil
}

func (c *concordRPC) enqueueFrame(data []byte) bool {
	if c.closed.Load() {
		return false
	}
	frame := append([]byte(nil), data...)
	c.inMu.Lock()
	c.inQueue = append(c.inQueue, frame)
	c.inMu.Unlock()
	select {
	case c.inNotify <- struct{}{}:
	default:
	}
	return true
}

func (c *concordRPC) onSessionReleased() {
	c.markClosed(errors.New("concord session released"))
}

func (c *concordRPC) markClosed(cause error) {
	if !c.closed.CompareAndSwap(false, true) {
		return
	}
	close(c.done)
	c.pendingMu.Lock()
	for id, entry := range c.pending {
		delete(c.pending, id)
		entry.ch <- concordRawReply{err: cause}
	}
	c.pendingMu.Unlock()
	c.subsMu.Lock()
	c.subs = make(map[uint64]concordStreamHandler)
	c.subsMu.Unlock()
	c.inMu.Lock()
	c.inQueue = nil
	c.inMu.Unlock()
}

func (c *concordRPC) Close() {
	if c == nil {
		return
	}
	c.markClosed(errors.New("concord session closed"))
	if c.session != nil {
		c.session.Close()
	}
}

func (c *concordRPC) pump() {
	for {
		c.inMu.Lock()
		batch := c.inQueue
		c.inQueue = nil
		c.inMu.Unlock()

		for _, frame := range batch {
			c.dispatchFrame(frame)
		}

		select {
		case <-c.inNotify:
		case <-c.done:
			return
		}
	}
}

type concordWireEnvelope struct {
	ID     *uint64          `json:"id,omitempty"`
	Method string           `json:"method,omitempty"`
	Params json.RawMessage  `json:"params,omitempty"`
	Result json.RawMessage  `json:"result,omitempty"`
	Error  *concordRPCError `json:"error,omitempty"`
}

type concordEventParams struct {
	Sub     uint64            `json:"sub"`
	Seq     uint64            `json:"seq"`
	Data    []json.RawMessage `json:"data"`
	Dropped uint64            `json:"dropped"`
	Resync  bool              `json:"resync"`
}

func (c *concordRPC) dispatchFrame(frame []byte) {
	var env concordWireEnvelope
	if err := json.Unmarshal(frame, &env); err != nil {
		return
	}
	if env.Method == "$/event" {
		var ev concordEventParams
		if err := json.Unmarshal(env.Params, &ev); err != nil {
			return
		}
		c.subsMu.RLock()
		handler := c.subs[ev.Sub]
		c.subsMu.RUnlock()
		if handler != nil {
			handler(ev.Data, ev.Dropped, ev.Resync)
			if !ev.Resync {
				c.sendCredit(ev.Sub, 1)
			}
		}
		return
	}
	if env.ID == nil {
		return
	}
	id := *env.ID
	c.pendingMu.Lock()
	entry, ok := c.pending[id]
	if ok {
		delete(c.pending, id)
	}
	c.pendingMu.Unlock()
	if !ok {
		return
	}
	if env.Error != nil {
		entry.ch <- concordRawReply{err: env.Error}
		return
	}
	if entry.onSub != nil || entry.onSnapshot != nil {
		var subEnv struct {
			Sub      uint64          `json:"sub"`
			Snapshot json.RawMessage `json:"snapshot"`
		}
		if json.Unmarshal(env.Result, &subEnv) == nil {
			if entry.onSnapshot != nil && len(subEnv.Snapshot) > 0 {
				entry.onSnapshot(subEnv.Snapshot)
			}
			if entry.onSub != nil && subEnv.Sub != 0 {
				c.subsMu.Lock()
				c.subs[subEnv.Sub] = entry.onSub
				c.subsMu.Unlock()
			}
		}
	}
	entry.ch <- concordRawReply{result: env.Result}
}

func (c *concordRPC) sendNotification(method string, params any) {
	if c.closed.Load() || c.session == nil {
		return
	}
	payload, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"method":  method,
		"params":  params,
	})
	if err != nil {
		return
	}
	_ = c.session.Send(payload)
}

func (c *concordRPC) sendCredit(sub uint64, count uint64) {
	c.sendNotification("$/credit", map[string]uint64{
		"sub": sub,
		"n":   count,
	})
}

func (c *concordRPC) sendCancel(id uint64) {
	c.sendNotification("$/cancel", map[string]uint64{
		"id": id,
	})
}

func (c *concordRPC) unsubscribe(reqID, subID uint64) {
	c.subsMu.Lock()
	delete(c.subs, subID)
	c.subsMu.Unlock()
	c.sendCancel(reqID)
}

func (c *concordRPC) Call(ctx context.Context, method string, params any, out any) error {
	raw, _, err := c.callRaw(ctx, method, params, nil, nil)
	if err != nil {
		return err
	}
	if out != nil && len(raw) > 0 {
		if err := json.Unmarshal(raw, out); err != nil {
			return fmt.Errorf("decode %s reply: %w", method, err)
		}
	}
	return nil
}

func (c *concordRPC) callRaw(
	ctx context.Context,
	method string,
	params any,
	onSnapshot func(json.RawMessage),
	onSub concordStreamHandler,
) (json.RawMessage, uint64, error) {
	if c == nil || c.closed.Load() {
		return nil, 0, errors.New("concord rpc is closed")
	}
	if err := ctx.Err(); err != nil {
		return nil, 0, err
	}
	if params == nil {
		params = struct{}{}
	}
	id := c.nextID.Add(1)
	wire, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"id":      id,
		"method":  method,
		"params":  params,
	})
	if err != nil {
		return nil, 0, err
	}
	replyCh := make(chan concordRawReply, 1)
	c.pendingMu.Lock()
	if c.closed.Load() {
		c.pendingMu.Unlock()
		return nil, 0, errors.New("concord rpc is closed")
	}
	c.pending[id] = concordPending{ch: replyCh, onSub: onSub, onSnapshot: onSnapshot}
	c.pendingMu.Unlock()

	if err := c.session.Send(wire); err != nil {
		c.pendingMu.Lock()
		delete(c.pending, id)
		c.pendingMu.Unlock()
		return nil, 0, err
	}

	select {
	case reply := <-replyCh:
		return reply.result, id, reply.err
	case <-ctx.Done():
		c.pendingMu.Lock()
		_, wasPending := c.pending[id]
		delete(c.pending, id)
		c.pendingMu.Unlock()
		if !wasPending {
			// dispatchFrame or markClosed already removed id from pending and
			// will always deliver one reply to replyCh; drain it so any
			// subscription registered concurrently is cleanly unsubscribed.
			reply := <-replyCh
			if reply.err == nil && onSub != nil && len(reply.result) > 0 {
				var subEnv struct {
					Sub uint64 `json:"sub"`
				}
				if json.Unmarshal(reply.result, &subEnv) == nil && subEnv.Sub != 0 {
					c.unsubscribe(id, subEnv.Sub)
					return nil, 0, ctx.Err()
				}
			}
		}
		c.sendCancel(id)
		return nil, 0, ctx.Err()
	case <-c.done:
		return nil, 0, errors.New("concord rpc closed")
	}
}

func (c *concordRPC) Subscribe(
	ctx context.Context,
	method string,
	params any,
	handler concordStreamHandler,
) (*concordSubscription, json.RawMessage, error) {
	return c.SubscribeWithSnapshot(ctx, method, params, nil, handler)
}

func (c *concordRPC) SubscribeWithSnapshot(
	ctx context.Context,
	method string,
	params any,
	onSnapshot func(json.RawMessage),
	handler concordStreamHandler,
) (*concordSubscription, json.RawMessage, error) {
	raw, reqID, err := c.callRaw(ctx, method, params, onSnapshot, handler)
	if err != nil {
		return nil, nil, err
	}
	var envelope struct {
		Sub      uint64          `json:"sub"`
		Snapshot json.RawMessage `json:"snapshot"`
	}
	if err := json.Unmarshal(raw, &envelope); err != nil {
		c.sendCancel(reqID)
		return nil, nil, fmt.Errorf("decode %s stream reply: %w", method, err)
	}
	if envelope.Sub == 0 {
		c.sendCancel(reqID)
		return nil, nil, fmt.Errorf("%s returned invalid sub id 0", method)
	}
	return &concordSubscription{
		client: c,
		reqID:  reqID,
		subID:  envelope.Sub,
	}, envelope.Snapshot, nil
}
