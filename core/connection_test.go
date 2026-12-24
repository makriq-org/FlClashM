package main

import (
	"encoding/json"
	"sync/atomic"
	"testing"
)

func TestStoppingClosesOpenConnectionsInConcord(t *testing.T) {
	var closedAll atomic.Bool
	var stoppedEngine atomic.Bool

	_, sess := withMockConcord(t, func(method string, params json.RawMessage, _ *mockConcordSession) (any, error) {
		switch method {
		case "engine.stop":
			stoppedEngine.Store(true)
			return map[string]any{}, nil
		case "connection.close":
			var p struct {
				All bool `json:"all"`
			}
			if json.Unmarshal(params, &p) == nil && p.All {
				closedAll.Store(true)
			}
			return map[string]any{}, nil
		}
		return nil, nil
	})

	sub := sess.subFor("connection.watch")
	if sub == 0 {
		t.Fatal("connection.watch was not subscribed")
	}
	sess.emitEvent(sub, 1, []any{
		map[string]any{
			"opened": []any{
				map[string]any{
					"id":              42,
					"start":           1700000000000,
					"network":         "tcp",
					"sourceIp":        "127.0.0.1",
					"sourcePort":      12345,
					"destinationIp":   "1.1.1.1",
					"destinationPort": 443,
					"inboundType":     "mixed",
					"chains":          []string{"DIRECT"},
					"rule":            "MATCH",
					"upload":          100,
					"download":        200,
				},
			},
		},
	}, false)

	handleStopListener()

	if !stoppedEngine.Load() {
		t.Error("handleStopListener did not call engine.stop")
	}
	if !closedAll.Load() {
		t.Error("handleStopListener did not close open connections via connection.close")
	}
}
