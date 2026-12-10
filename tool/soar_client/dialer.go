package main

import (
	"context"
	"errors"
	"net"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const (
	soarMaxStreams   = 64
	soarReclaimDelay = 30 * time.Second
	soarDrainTimeout = 2 * time.Minute
	soarMaxDraining  = 4
)

type dialClient interface {
	DialContext(ctx context.Context, network, addr string) (net.Conn, error)
	Close() error
}

type dirtyMarker interface {
	MarkDirty()
}

type managedClient struct {
	client       dialClient
	active       int
	dirty        bool
	retired      bool
	rotated      bool
	retiredFlag  *atomic.Bool
	retiredAt    time.Time
	reclaimTimer *time.Timer
	reclaimGen   uint64
	drainTimer   *time.Timer
	closeOnce    sync.Once
}

func (mc *managedClient) markRetiredFlag() {
	if mc.retiredFlag != nil {
		mc.retiredFlag.Store(true)
	}
}

func (mc *managedClient) closeClient() {
	mc.closeOnce.Do(func() {
		_ = mc.client.Close()
	})
}

// soarDialer manages a soar.Client and recovers stream slots that soar.Conn.Close()
// leaves occupied when upload data or FIN remains unacknowledged by the peer.
type soarDialer struct {
	newClient    func(canStore func() bool) (dialClient, error)
	maxStreams   int
	reclaimDelay time.Duration
	drainTimeout time.Duration
	maxDraining  int

	mu       sync.Mutex
	current  *managedClient
	draining map[*managedClient]struct{}
	closed   bool
}

func newSoarDialer(factory func() (dialClient, error)) (*soarDialer, error) {
	return newSoarDialerWithCacheGuard(func(_ func() bool) (dialClient, error) {
		return factory()
	})
}

func newSoarDialerWithCacheGuard(factory func(canStore func() bool) (dialClient, error)) (*soarDialer, error) {
	retiredFlag := &atomic.Bool{}
	initial, err := factory(func() bool { return !retiredFlag.Load() })
	if err != nil {
		retiredFlag.Store(true)
		return nil, err
	}
	return &soarDialer{
		newClient:    factory,
		maxStreams:   soarMaxStreams,
		reclaimDelay: soarReclaimDelay,
		drainTimeout: soarDrainTimeout,
		maxDraining:  soarMaxDraining,
		current:      &managedClient{client: initial, retiredFlag: retiredFlag},
		draining:     make(map[*managedClient]struct{}),
	}, nil
}

func (d *soarDialer) maxStreamsLimit() int {
	if d.maxStreams > 0 {
		return d.maxStreams
	}
	return soarMaxStreams
}

func (d *soarDialer) reclaimWait() time.Duration {
	if d.reclaimDelay > 0 {
		return d.reclaimDelay
	}
	return soarReclaimDelay
}

func (d *soarDialer) drainWait() time.Duration {
	if d.drainTimeout > 0 {
		return d.drainTimeout
	}
	return soarDrainTimeout
}

func (d *soarDialer) maxDrainingClients() int {
	if d.maxDraining > 0 {
		return d.maxDraining
	}
	return soarMaxDraining
}

func (d *soarDialer) acquire() (*managedClient, error) {
	d.mu.Lock()
	if d.closed {
		d.mu.Unlock()
		return nil, net.ErrClosed
	}
	if d.current != nil {
		mc := d.current
		d.stopReclaimLocked(mc)
		mc.active++
		d.mu.Unlock()
		return mc, nil
	}
	d.mu.Unlock()

	retiredFlag := &atomic.Bool{}
	created, err := d.newClient(func() bool { return !retiredFlag.Load() })
	if err != nil {
		retiredFlag.Store(true)
		return nil, err
	}

	d.mu.Lock()
	if d.closed {
		retiredFlag.Store(true)
		d.mu.Unlock()
		_ = created.Close()
		return nil, net.ErrClosed
	}
	if d.current != nil {
		retiredFlag.Store(true)
		mc := d.current
		d.stopReclaimLocked(mc)
		mc.active++
		d.mu.Unlock()
		_ = created.Close()
		return mc, nil
	}
	mc := &managedClient{client: created, active: 1, retiredFlag: retiredFlag}
	d.current = mc
	d.mu.Unlock()
	return mc, nil
}

func (d *soarDialer) DialContext(ctx context.Context, network, addr string) (net.Conn, error) {
	for attempt := 0; attempt < 2; attempt++ {
		mc, err := d.acquire()
		if err != nil {
			return nil, err
		}
		conn, err := mc.client.DialContext(ctx, network, addr)
		if err == nil {
			return &trackedConn{Conn: conn, dialer: d, mc: mc}, nil
		}

		rotate := false
		var toClose []*managedClient
		d.mu.Lock()
		mc.active--
		if mc.retired {
			if mc.active == 0 {
				if evicted := d.removeDrainingLocked(mc); evicted != nil {
					toClose = append(toClose, evicted)
				}
			}
			if attempt == 0 && isTooManyStreamsErr(err) && mc.rotated && !d.closed {
				rotate = true
			}
		} else if attempt == 0 && isTooManyStreamsErr(err) && mc == d.current && mc.active < d.maxStreamsLimit() {
			// Fewer active SOCKS5 streams than MaxStreams while soar reports
			// "too many streams" means closed streams are pinned unacknowledged.
			// Retire this client (draining any remaining live streams up to
			// drainTimeout, evicting the oldest draining client if at capacity)
			// and dial on a fresh client.
			d.stopReclaimLocked(mc)
			mc.retired = true
			mc.rotated = true
			mc.markRetiredFlag()
			mc.retiredAt = time.Now()
			d.current = nil
			if mc.active == 0 {
				toClose = append(toClose, mc)
			} else {
				if len(d.draining) >= d.maxDrainingClients() {
					if oldest := d.evictOldestDrainingLocked(); oldest != nil {
						toClose = append(toClose, oldest)
					}
				}
				d.addDrainingLocked(mc)
			}
			rotate = true
		} else if mc.dirty && mc.active == 0 && !d.closed {
			d.scheduleReclaimLocked(mc)
		}
		d.mu.Unlock()

		for _, c := range toClose {
			c.closeClient()
		}
		if !rotate {
			return nil, err
		}
	}
	return nil, errors.New("soar: failed to dial after client rotation")
}

func (d *soarDialer) markDirty(mc *managedClient) {
	d.mu.Lock()
	mc.dirty = true
	d.mu.Unlock()
}

func (d *soarDialer) release(mc *managedClient) {
	var toClose *managedClient
	d.mu.Lock()
	mc.active--
	if mc.retired {
		if mc.active == 0 {
			toClose = d.removeDrainingLocked(mc)
		}
	} else if mc.dirty && mc.active == 0 && !d.closed && mc == d.current {
		d.scheduleReclaimLocked(mc)
	}
	d.mu.Unlock()

	if toClose != nil {
		toClose.closeClient()
	}
}

func (d *soarDialer) addDrainingLocked(mc *managedClient) {
	d.draining[mc] = struct{}{}
	mc.drainTimer = time.AfterFunc(d.drainWait(), func() {
		d.forceCloseDraining(mc)
	})
}

func (d *soarDialer) removeDrainingLocked(mc *managedClient) *managedClient {
	if _, ok := d.draining[mc]; !ok {
		return nil
	}
	delete(d.draining, mc)
	if mc.drainTimer != nil {
		mc.drainTimer.Stop()
		mc.drainTimer = nil
	}
	return mc
}

func (d *soarDialer) evictOldestDrainingLocked() *managedClient {
	var oldest *managedClient
	for mc := range d.draining {
		if oldest == nil || mc.retiredAt.Before(oldest.retiredAt) {
			oldest = mc
		}
	}
	if oldest == nil {
		return nil
	}
	return d.removeDrainingLocked(oldest)
}

func (d *soarDialer) forceCloseDraining(mc *managedClient) {
	d.mu.Lock()
	toClose := d.removeDrainingLocked(mc)
	d.mu.Unlock()
	if toClose != nil {
		toClose.closeClient()
	}
}

func (d *soarDialer) stopReclaimLocked(mc *managedClient) {
	mc.reclaimGen++
	if mc.reclaimTimer != nil {
		mc.reclaimTimer.Stop()
		mc.reclaimTimer = nil
	}
}

func (d *soarDialer) scheduleReclaimLocked(mc *managedClient) {
	mc.reclaimGen++
	gen := mc.reclaimGen
	if mc.reclaimTimer != nil {
		mc.reclaimTimer.Stop()
	}
	mc.reclaimTimer = time.AfterFunc(d.reclaimWait(), func() {
		d.reclaimIfIdle(mc, gen)
	})
}

func (d *soarDialer) reclaimIfIdle(mc *managedClient, gen uint64) {
	d.mu.Lock()
	if d.closed || mc.retired || mc != d.current || mc.active != 0 || !mc.dirty || mc.reclaimGen != gen {
		d.mu.Unlock()
		return
	}
	mc.reclaimTimer = nil
	mc.retired = true
	mc.markRetiredFlag()
	d.current = nil
	d.mu.Unlock()

	mc.closeClient()
}

func (d *soarDialer) Close() error {
	d.mu.Lock()
	if d.closed {
		d.mu.Unlock()
		return nil
	}
	d.closed = true
	var toClose []*managedClient
	if d.current != nil {
		d.stopReclaimLocked(d.current)
		d.current.retired = true
		d.current.markRetiredFlag()
		toClose = append(toClose, d.current)
		d.current = nil
	}
	for mc := range d.draining {
		d.stopReclaimLocked(mc)
		mc.markRetiredFlag()
		if mc.drainTimer != nil {
			mc.drainTimer.Stop()
			mc.drainTimer = nil
		}
		toClose = append(toClose, mc)
		delete(d.draining, mc)
	}
	d.mu.Unlock()

	for _, mc := range toClose {
		mc.closeClient()
	}
	return nil
}

func isTooManyStreamsErr(err error) bool {
	return err != nil && strings.Contains(err.Error(), "too many streams")
}

type trackedConn struct {
	net.Conn
	dialer    *soarDialer
	mc        *managedClient
	closeOnce sync.Once
}

func (c *trackedConn) MarkDirty() {
	c.dialer.markDirty(c.mc)
}

func (c *trackedConn) CloseWrite() error {
	if cw, ok := c.Conn.(closeWriter); ok {
		return cw.CloseWrite()
	}
	return c.Close()
}

func (c *trackedConn) Close() error {
	var err error
	c.closeOnce.Do(func() {
		err = c.Conn.Close()
		c.dialer.release(c.mc)
	})
	return err
}
