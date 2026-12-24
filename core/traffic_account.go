package main

import (
	"sync"
	"sync/atomic"
	"time"
)

type trafficTotals struct {
	up, down atomic.Int64
}

func (t *trafficTotals) add(up, down int64) {
	if up != 0 {
		t.up.Add(up)
	}
	if down != 0 {
		t.down.Add(down)
	}
}

func (t *trafficTotals) reset() {
	t.up.Store(0)
	t.down.Store(0)
}

var proxiedTraffic trafficTotals

// The host asks once a second; the speed is what moved since it last asked.
var proxiedSpeed struct {
	sync.Mutex
	up, down int64
	at       time.Time
}

func proxiedTrafficNow() (up, down int64) {
	totalUp, totalDown := proxiedTraffic.up.Load(), proxiedTraffic.down.Load()
	now := time.Now()
	proxiedSpeed.Lock()
	defer proxiedSpeed.Unlock()
	elapsed := now.Sub(proxiedSpeed.at)
	lastUp, lastDown := proxiedSpeed.up, proxiedSpeed.down
	proxiedSpeed.up, proxiedSpeed.down, proxiedSpeed.at = totalUp, totalDown, now
	if lastUp == 0 && lastDown == 0 && elapsed > time.Hour || elapsed <= 0 {
		return 0, 0
	}
	scale := float64(time.Second) / float64(elapsed)
	return int64(float64(totalUp-lastUp) * scale), int64(float64(totalDown-lastDown) * scale)
}

func resetProxiedTraffic() {
	proxiedTraffic.reset()
	proxiedSpeed.Lock()
	proxiedSpeed.up, proxiedSpeed.down, proxiedSpeed.at = 0, 0, time.Now()
	proxiedSpeed.Unlock()
}
