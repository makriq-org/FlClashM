package main

import (
	"context"
	"maps"
	"sync"
	"time"
)

const routePollInterval = time.Second

type routeTracker struct {
	mu             sync.Mutex
	epoch          uint64
	picksVersion   uint64
	picks          map[string]string
	providerStamps map[string]int64
	watched        bool
	watchSeq       uint64
	stopPoll       context.CancelFunc
}

var (
	currentRoute routeTracker

	publishRoute = func(state RouteState) {
		queueRoutePublication(state)
	}
)

var routeDelivery struct {
	once  sync.Once
	queue chan RouteState
}

// A route update can originate while the engine lock is held. Coalesce pending
// snapshots and deliver outside that lock, so a JNI upcall cannot re-enter it.
func queueRoutePublication(state RouteState) {
	routeDelivery.once.Do(func() {
		routeDelivery.queue = make(chan RouteState, 1)
		go func() {
			for value := range routeDelivery.queue {
				if hostWantsEvents() {
					sendMessage(Message{Type: RouteChangedMessage, Data: value})
				}
			}
		}()
	})
	select {
	case routeDelivery.queue <- state:
	default:
		select {
		case <-routeDelivery.queue:
		default:
		}
		select {
		case routeDelivery.queue <- state:
		default:
		}
	}
}

func routeStateLocked() RouteState {
	picks := currentRoute.picks
	if picks == nil {
		picks = map[string]string{}
	}
	return RouteState{
		CoreEpoch:    currentRoute.epoch,
		PicksVersion: currentRoute.picksVersion,
		Picks:        maps.Clone(picks),
	}
}

func routeState() RouteState {
	currentRoute.mu.Lock()
	defer currentRoute.mu.Unlock()
	return routeStateLocked()
}

func routeStamp() (epoch, picksVersion uint64) {
	currentRoute.mu.Lock()
	defer currentRoute.mu.Unlock()
	return currentRoute.epoch, currentRoute.picksVersion
}

func readPicks() (picks map[string]string, picksOK bool, stamps map[string]int64, stampsOK bool) {
	picks = map[string]string{}
	stamps = map[string]int64{}

	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		groups, err := engine.ProxyGroups(ctx)
		if err == nil && groups != nil {
			picksOK = true
			for _, g := range groups.Groups {
				if g.Now != "" {
					picks[g.Name] = g.Now
				}
			}
		}
		providers, err := engine.Providers(ctx)
		if err == nil {
			stampsOK = true
			for _, p := range providers {
				var ts int64
				if p.UpdatedAt != nil {
					ts = *p.UpdatedAt
				}
				stamps[p.Type+":"+p.Name] = ts
			}
		}
		cancel()
		return picks, picksOK, stamps, stampsOK
	}

	// Fallback for unit tests using testProxies without libconcord.so.
	testProxiesMu.RLock()
	for name, proxy := range testProxies {
		if pick := proxy.Pick(); pick != nil {
			picks[name] = pick.Name()
		}
	}
	testProxiesMu.RUnlock()
	return picks, true, stamps, true
}

// A provider that swapped its list is a structural change. The caller holds selectMu.
func refreshRouteLocked(structural bool) {
	picks, picksOK, stamps, stampsOK := readPicks()

	currentRoute.mu.Lock()
	if stampsOK {
		if currentRoute.providerStamps != nil && !maps.Equal(stamps, currentRoute.providerStamps) {
			structural = true
		}
		currentRoute.providerStamps = stamps
	}
	if structural {
		currentRoute.epoch++
	}
	changed := structural
	if picksOK && !maps.Equal(picks, currentRoute.picks) {
		currentRoute.picks = picks
		currentRoute.picksVersion++
		changed = true
	}
	if !changed || !currentRoute.watched {
		currentRoute.mu.Unlock()
		return
	}
	state := routeStateLocked()
	currentRoute.mu.Unlock()
	publishRoute(state)
}

func refreshRoute() {
	selectMu.Lock()
	defer selectMu.Unlock()
	refreshRouteLocked(false)
}

func bumpRouteEpoch() {
	selectMu.Lock()
	defer selectMu.Unlock()
	refreshRouteLocked(true)
}

func handleWatchRoute(watch bool, seq uint64) RouteState {
	refreshRoute()

	currentRoute.mu.Lock()
	defer currentRoute.mu.Unlock()
	if seq < currentRoute.watchSeq {
		return routeStateLocked()
	}
	currentRoute.watchSeq = seq
	currentRoute.watched = watch
	if watch && currentRoute.stopPoll == nil {
		ctx, cancel := context.WithCancel(context.Background())
		currentRoute.stopPoll = cancel
		go pollRoute(ctx)
	}
	if !watch {
		stopRoutePollLocked()
	}
	return routeStateLocked()
}

func stopRouteWatch() {
	currentRoute.mu.Lock()
	defer currentRoute.mu.Unlock()
	currentRoute.watchSeq = max(currentRoute.watchSeq, methodCallSeq.Add(1))
	currentRoute.watched = false
	stopRoutePollLocked()
}

func stopRoutePollLocked() {
	if currentRoute.stopPoll != nil {
		currentRoute.stopPoll()
		currentRoute.stopPoll = nil
	}
}

func pollRoute(ctx context.Context) {
	ticker := time.NewTicker(routePollInterval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			if diagnosticRunning() {
				refreshRoute()
			}
		}
	}
}
