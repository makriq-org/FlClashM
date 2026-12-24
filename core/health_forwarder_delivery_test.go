//go:build !cgo

package main

import (
	"encoding/json"
	"net"
	"testing"
	"time"
)

// Exercise the real host wire transport; the cgo host has no JNI listener.
func TestConcordDelayEventIsDeliveredOverHostTransport(t *testing.T) {
	producer, consumer := net.Pipe()
	connMu.Lock()
	previousConnection := conn
	conn = producer
	connMu.Unlock()
	t.Cleanup(func() {
		_ = producer.Close()
		_ = consumer.Close()
		connMu.Lock()
		conn = previousConnection
		connMu.Unlock()
	})

	_, sess := withMockConcord(t, nil)
	previousUI := uiActive.Swap(true)
	t.Cleanup(func() { uiActive.Store(previousUI) })

	delivered := make(chan Delay, 1)
	deliveryError := make(chan error, 1)
	_ = consumer.SetReadDeadline(time.Now().Add(5 * time.Second))
	go func() {
		decoder := json.NewDecoder(consumer)
		for {
			var result struct {
				Method Method `json:"method"`
				Data   struct {
					Type MessageType `json:"type"`
					Data Delay       `json:"data"`
				} `json:"data"`
			}
			if err := decoder.Decode(&result); err != nil {
				deliveryError <- err
				return
			}
			if result.Method == messageMethod && result.Data.Type == DelayMessage && result.Data.Data.Name == "slow-health-test" {
				delivered <- result.Data.Data
				return
			}
		}
	}()

	evSub := sess.subFor("events.watch")
	if evSub == 0 {
		t.Fatal("events.watch was not subscribed")
	}
	sess.emitEvent(evSub, 1, []any{
		map[string]any{
			"type":  "delay",
			"name":  "slow-health-test",
			"url":   "https://example.test/204",
			"value": 47,
		},
	}, false)

	select {
	case delay := <-delivered:
		if delay.Value != 47 || delay.Url != "https://example.test/204" {
			t.Fatalf("unexpected delivered delay: %+v", delay)
		}
	case err := <-deliveryError:
		t.Fatal("ping delivery failed", err)
	case <-time.After(2 * time.Second):
		t.Fatal("completed ping was not delivered")
	}
}
