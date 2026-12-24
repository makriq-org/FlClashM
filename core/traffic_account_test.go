package main

import (
	"encoding/json"
	"testing"
	"time"
)

func TestTrafficWatchSeparatesAllAndProxiedTraffic(t *testing.T) {
	_, sess := withMockConcord(t, nil)

	allSub := sess.subFor("traffic.watch:all")
	proxySub := sess.subFor("traffic.watch:proxy")
	if allSub == 0 || proxySub == 0 {
		t.Fatalf("expected both traffic subscriptions, got all=%d proxy=%d", allSub, proxySub)
	}

	sess.emitEvent(allSub, 1, []any{
		map[string]int64{"up": 100, "down": 200, "totalUp": 1000, "totalDown": 2000},
	}, false)
	sess.emitEvent(proxySub, 1, []any{
		map[string]int64{"up": 40, "down": 80, "totalUp": 400, "totalDown": 800},
	}, false)

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if engine.Traffic(false).TotalDown == 2000 && engine.Traffic(true).TotalDown == 800 {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}

	var allNow, proxyNow, allTotal, proxyTotal map[string]int64
	_ = json.Unmarshal([]byte(handleGetTrafficFiltered(false)), &allNow)
	_ = json.Unmarshal([]byte(handleGetTrafficFiltered(true)), &proxyNow)
	_ = json.Unmarshal([]byte(handleGetTotalTrafficFiltered(false)), &allTotal)
	_ = json.Unmarshal([]byte(handleGetTotalTrafficFiltered(true)), &proxyTotal)

	if allNow["up"] != 100 || allNow["down"] != 200 {
		t.Fatalf("all traffic now = %v, want up=100 down=200", allNow)
	}
	if proxyNow["up"] != 40 || proxyNow["down"] != 80 {
		t.Fatalf("proxy traffic now = %v, want up=40 down=80", proxyNow)
	}
	if allTotal["up"] != 1000 || allTotal["down"] != 2000 {
		t.Fatalf("all traffic total = %v, want up=1000 down=2000", allTotal)
	}
	if proxyTotal["up"] != 400 || proxyTotal["down"] != 800 {
		t.Fatalf("proxy traffic total = %v, want up=400 down=800", proxyTotal)
	}

	handleResetTraffic()
	if got := engine.Traffic(false); got.TotalUp != 0 || got.TotalDown != 0 {
		t.Fatalf("traffic not reset: %+v", got)
	}
}

func TestProxiedTrafficFallbackCounterAndReset(t *testing.T) {
	resetProxiedTraffic()
	proxiedTraffic.add(120, 340)
	if proxiedTraffic.up.Load() != 120 || proxiedTraffic.down.Load() != 340 {
		t.Fatalf("unexpected totals: up=%d down=%d", proxiedTraffic.up.Load(), proxiedTraffic.down.Load())
	}
	resetProxiedTraffic()
	if proxiedTraffic.up.Load() != 0 || proxiedTraffic.down.Load() != 0 {
		t.Fatal("resetProxiedTraffic did not clear counters")
	}
}
