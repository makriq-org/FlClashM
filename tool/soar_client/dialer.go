package main

import (
	"context"
	"errors"
	"net"
	"strings"
	"sync"
	"time"
)

const (
	soarMaxStreams   = 64
	soarReclaimDelay = 30 * time.Second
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
	reclaimTimer *time.Timer
	closeOnce    sync.Once
}

func (mc *managedClient) closeClient() {
	mc.closeOnce.Do(func() {
		_ = mc.client.Close()
	})
}

// soarDialer manages a soar.Client and recovers stream slots that soar.Conn.Close()
// leaves occupied when upload data or FIN remains unacknowledged by the peer.
type soarDialer struct {
	newClient    func() (dialClient, error)
	maxStreams   int
	reclaimDelay time.Duration
	maxDraining  int

	mu       sync.Mutex
	current  *managedClient
	draining map[*managedClient]struct{}
	closed   bool
}

func newSoarDialer(factory func() (dialClient, error)) (*soarDialer, error) {
	initial, err := factory()
	if err != nil {
		return nil, err
	}
	return &soarDialer{
		newClient:    factory,
		maxStreams:   soarMaxStreams,
		reclaimDelay: soarReclaimDelay,
		maxDraining:  soarMaxDraining,
		current:      &managedClient{client: initial},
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
		if mc.reclaimTimer != nil {
			mc.reclaimTimer.Stop()
			mc.reclaimTimer = nil
		}
		mc.active++
		d.mu.Unlock()
		return mc, nil
	}
	d.mu.Unlock()

	created, err := d.newClient()
	if err != nil {
		return nil, err
	}

	d.mu.Lock()
	if d.closed {
		d.mu.Unlock()
		_ = created.Close()
		return nil, net.ErrClosed
	}
	if d.current != nil {
		mc := d.current
		if mc.reclaimTimer != nil {
			mc.reclaimTimer.Stop()
			mc.reclaimTimer = nil
		}
		mc.active++
		d.mu.Unlock()
		_ = created.Close()
		return mc, nil
	}
	mc := &managedClient{client: created, active: 1}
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
		var toClose *managedClient
		d.mu.Lock()
		mc.active--
		if mc.retired {
			if mc.active == 0 {
				delete(d.draining, mc)
				toClose = mc
			}
		} else if attempt == 0 && isTooManyStreamsErr(err) && mc == d.current && mc.active < d.maxStreamsLimit() && len(d.draining) < d.maxDrainingClients() {
			// Fewer active SOCKS5 streams than MaxStreams while soar reports
			// "too many streams" means closed streams are pinned unacknowledged.
			// Retire this client (draining any remaining live streams) and dial on a fresh one.
			if mc.reclaimTimer != nil {
				mc.reclaimTimer.Stop()
				mc.reclaimTimer = nil
			}
			mc.retired = true
			d.current = nil
			if mc.active == 0 {
				toClose = mc
			} else {
				d.draining[mc] = struct{}{}
			}
			rotate = true
		} else if mc.dirty && mc.active == 0 && !d.closed {
			d.scheduleReclaimLocked(mc)
		}
		d.mu.Unlock()

		if toClose != nil {
			toClose.closeClient()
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
			delete(d.draining, mc)
			toClose = mc
		}
	} else if mc.dirty && mc.active == 0 && !d.closed && mc == d.current {
		d.scheduleReclaimLocked(mc)
	}
	d.mu.Unlock()

	if toClose != nil {
		toClose.closeClient()
	}
}

func (d *soarDialer) scheduleReclaimLocked(mc *managedClient) {
	if mc.reclaimTimer != nil {
		mc.reclaimTimer.Stop()
	}
	mc.reclaimTimer = time.AfterFunc(d.reclaimWait(), func() {
		d.reclaimIfIdle(mc)
	})
}

func (d *soarDialer) reclaimIfIdle(mc *managedClient) {
	d.mu.Lock()
	if d.closed || mc.retired || mc != d.current || mc.active != 0 || !mc.dirty {
		d.mu.Unlock()
		return
	}
	mc.reclaimTimer = nil
	mc.retired = true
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
		if d.current.reclaimTimer != nil {
			d.current.reclaimTimer.Stop()
			d.current.reclaimTimer = nil
		}
		d.current.retired = true
		toClose = append(toClose, d.current)
		d.current = nil
	}
	for mc := range d.draining {
		if mc.reclaimTimer != nil {
			mc.reclaimTimer.Stop()
			mc.reclaimTimer = nil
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
