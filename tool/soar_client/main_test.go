package main

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net"
	"os"
	"path/filepath"
	"slices"
	"sync"
	"testing"
	"time"

	"github.com/getlantern/soar"
)

func TestSOCKS5AuthAndConnectThroughSoar(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}

	// Start a local echo server as the remote target.
	echoLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer echoLn.Close()
	go func() {
		for {
			c, err := echoLn.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				_, _ = io.Copy(conn, conn)
			}(c)
		}
	}()

	// Start an in-process Soar authoritative server on loopback UDP.
	dnsPC, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithCancel(context.Background())

	serveErrCh := make(chan error, 1)
	go func() {
		serveErrCh <- soar.Serve(ctx, dnsPC, soar.ServerConfig{
			Zone:       "t.example.test",
			PrivateKey: priv,
			Dial: func(ctx context.Context, network, addr string) (net.Conn, error) {
				return (&net.Dialer{Timeout: 5 * time.Second}).DialContext(ctx, network, addr)
			},
			Logger: slog.New(slog.DiscardHandler),
		})
	}()
	t.Cleanup(func() {
		cancel()
		select {
		case err := <-serveErrCh:
			if err != nil && !errors.Is(err, context.Canceled) {
				t.Errorf("soar.Serve returned unexpected error: %v", err)
			}
		case <-time.After(5 * time.Second):
			_ = dnsPC.Close()
			t.Error("soar.Serve did not shut down in time")
		}
	})

	// Bind a free loopback port and hand the open listener directly to runWithListener.
	socksLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	socksAddr := socksLn.Addr().String()

	cfg := fileConfig{
		Zone:      "t.example.test",
		Pubkey:    base64.StdEncoding.EncodeToString(pub),
		Resolvers: []string{dnsPC.LocalAddr().String()},
		TCP:       "off",
		Socks: socksConfig{
			Listen:   socksAddr,
			Username: "test-user",
			Password: "test-password",
		},
	}

	errCh := make(chan error, 1)
	go func() {
		errCh <- runWithListener(ctx, socksLn, cfg, pub, slog.New(slog.DiscardHandler))
	}()

	// Wait for the SOCKS5 listener to accept connections, failing fast if run or Serve exits early.
	deadline := time.Now().Add(5 * time.Second)
	for {
		select {
		case err := <-errCh:
			t.Fatalf("soar client exited before becoming ready: %v", err)
		case err := <-serveErrCh:
			t.Fatalf("soar server exited before client became ready: %v", err)
		default:
		}
		conn, dialErr := net.DialTimeout("tcp", socksAddr, 200*time.Millisecond)
		if dialErr == nil {
			_ = conn.Close()
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("socks5 listener did not start: %v", dialErr)
		}
		time.Sleep(25 * time.Millisecond)
	}

	// 1. Wrong password must be rejected with an explicit RFC 1929 auth failure.
	badConn, err := net.DialTimeout("tcp", socksAddr, 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	_ = badConn.SetDeadline(time.Now().Add(5 * time.Second))
	authErr := socks5Auth(badConn, "test-user", "wrong")
	_ = badConn.Close()
	if !errors.Is(authErr, os.ErrPermission) {
		t.Fatalf("expected explicit authentication rejection (os.ErrPermission), got: %v", authErr)
	}

	// 2. UDP ASSOCIATE must be rejected.
	udpConn, err := net.DialTimeout("tcp", socksAddr, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer udpConn.Close()
	if err := socks5Auth(udpConn, "test-user", "test-password"); err != nil {
		t.Fatal(err)
	}
	if _, err := udpConn.Write([]byte{0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0}); err != nil {
		t.Fatal(err)
	}
	var rep [10]byte
	if _, err := io.ReadFull(udpConn, rep[:]); err != nil {
		t.Fatal(err)
	}
	if rep[1] != socksRepCmdUnsup {
		t.Fatalf("expected command unsupported (0x07), got 0x%02x", rep[1])
	}

	// 3. Valid CONNECT relays data through Soar to the echo server and back.
	payload := []byte("hello through soar dns tunnel")
	if err := socks5Connect(socksAddr, "test-user", "test-password", echoLn.Addr().String(), payload); err != nil {
		t.Fatalf("socks5 connect through soar failed: %v", err)
	}

	cancel()
	select {
	case err := <-errCh:
		if err != nil {
			t.Fatalf("run returned error on shutdown: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("soar client did not shut down in time")
	}
}

func TestLoadConfigAndCache(t *testing.T) {
	pub, _, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	cachePath := filepath.Join(dir, "cache", "resolvers.json")
	cfgPath := filepath.Join(dir, "config.json")
	raw, err := json.Marshal(fileConfig{
		Zone:      "t.example.com",
		Pubkey:    base64.StdEncoding.EncodeToString(pub),
		Resolvers: []string{"1.1.1.1:53"},
		TCP:       "only",
		CachePath: cachePath,
		Socks: socksConfig{
			Listen:   "127.0.0.1:36800",
			Username: "u",
			Password: "p",
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(cfgPath, raw, 0600); err != nil {
		t.Fatal(err)
	}
	cfg, key, err := loadConfig(cfgPath)
	if err != nil {
		t.Fatalf("loadConfig failed: %v", err)
	}
	if !bytes.Equal(key, pub) || cfg.TCP != "only" {
		t.Fatalf("unexpected loaded config: %+v", cfg)
	}

	cache := &fileResolverCache{path: cachePath}
	want := []string{"1.1.1.1:53", "8.8.8.8:53"}
	cache.Store(want)
	got := cache.Load()
	if !slices.Equal(got, want) {
		t.Fatalf("cache roundtrip mismatch: got %v want %v", got, want)
	}
}

func socks5Auth(conn net.Conn, user, pass string) error {
	if _, err := conn.Write([]byte{0x05, 0x01, 0x02}); err != nil {
		return err
	}
	var sel [2]byte
	if _, err := io.ReadFull(conn, sel[:]); err != nil {
		return err
	}
	if sel[0] != 0x05 || sel[1] != 0x02 {
		return io.ErrUnexpectedEOF
	}
	req := append([]byte{0x01, byte(len(user))}, user...)
	req = append(req, byte(len(pass)))
	req = append(req, pass...)
	if _, err := conn.Write(req); err != nil {
		return err
	}
	var res [2]byte
	if _, err := io.ReadFull(conn, res[:]); err != nil {
		return err
	}
	if res[1] != 0x00 {
		return os.ErrPermission
	}
	return nil
}

func socks5Connect(proxyAddr, user, pass, target string, echoPayload []byte) error {
	conn, err := net.DialTimeout("tcp", proxyAddr, 2*time.Second)
	if err != nil {
		return err
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(10 * time.Second))

	if err := socks5Auth(conn, user, pass); err != nil {
		return err
	}

	host, portText, err := net.SplitHostPort(target)
	if err != nil {
		return err
	}
	ip := net.ParseIP(host).To4()
	var port uint16
	for _, ch := range portText {
		port = port*10 + uint16(ch-'0')
	}
	req := make([]byte, 0, 10)
	req = append(req, 0x05, 0x01, 0x00, 0x01)
	req = append(req, ip...)
	req = binary.BigEndian.AppendUint16(req, port)
	if _, err := conn.Write(req); err != nil {
		return err
	}
	var rep [10]byte
	if _, err := io.ReadFull(conn, rep[:]); err != nil {
		return err
	}
	if rep[1] != 0x00 {
		return os.ErrInvalid
	}
	if len(echoPayload) == 0 {
		return nil
	}
	if _, err := conn.Write(echoPayload); err != nil {
		return err
	}
	got := make([]byte, len(echoPayload))
	if _, err := io.ReadFull(conn, got); err != nil {
		return err
	}
	if !bytes.Equal(got, echoPayload) {
		return io.ErrUnexpectedEOF
	}
	return nil
}

func TestSOCKS5SlowDialClearsHandshakeDeadline(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	srv := &socks5Server{
		username:         "u",
		password:         "p",
		handshakeTimeout: 50 * time.Millisecond,
		replyTimeout:     time.Second,
		dialTimeout:      time.Second,
		dial: func(ctx context.Context, network, addr string) (net.Conn, error) {
			// Exceed handshakeTimeout before dial completes.
			select {
			case <-time.After(120 * time.Millisecond):
			case <-ctx.Done():
				return nil, ctx.Err()
			}
			c1, c2 := net.Pipe()
			go func() {
				defer c2.Close()
				_, _ = io.Copy(c2, c2)
			}()
			return c1, nil
		},
	}

	done := make(chan error, 1)
	go func() {
		done <- srv.serve(ctx, ln)
	}()

	if err := socks5Connect(ln.Addr().String(), "u", "p", "127.0.0.1:80", []byte("after-slow-dial")); err != nil {
		t.Fatalf("slow dial past handshake timeout failed: %v", err)
	}

	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("serve failed: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("server did not shut down")
	}
}

type halfCloseMockConn struct {
	net.Conn
	readErr     error
	readBlock   chan struct{}
	closeOnce   sync.Once
	closed      bool
	closeWrites int
	mu          sync.Mutex
}

func (c *halfCloseMockConn) Read(p []byte) (int, error) {
	if c.readErr != nil {
		return 0, c.readErr
	}
	<-c.readBlock
	return 0, net.ErrClosed
}

func (c *halfCloseMockConn) Write(p []byte) (int, error) { return len(p), nil }

func (c *halfCloseMockConn) CloseWrite() error {
	c.mu.Lock()
	c.closeWrites++
	c.mu.Unlock()
	return nil
}

func (c *halfCloseMockConn) Close() error {
	c.closeOnce.Do(func() {
		c.mu.Lock()
		c.closed = true
		c.mu.Unlock()
		if c.readBlock != nil {
			close(c.readBlock)
		}
	})
	return nil
}

func (c *halfCloseMockConn) LocalAddr() net.Addr              { return &net.TCPAddr{} }
func (c *halfCloseMockConn) RemoteAddr() net.Addr             { return &net.TCPAddr{} }
func (c *halfCloseMockConn) SetDeadline(time.Time) error      { return nil }
func (c *halfCloseMockConn) SetReadDeadline(time.Time) error  { return nil }
func (c *halfCloseMockConn) SetWriteDeadline(time.Time) error { return nil }

func TestRelayClosesBothSidesOnCopyError(t *testing.T) {
	client := &halfCloseMockConn{readErr: errors.New("connection reset by peer")}
	remote := &halfCloseMockConn{readBlock: make(chan struct{})}

	done := make(chan struct{})
	go func() {
		relay(context.Background(), client, remote)
		close(done)
	}()

	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("relay hung after client read error")
	}

	remote.mu.Lock()
	defer remote.mu.Unlock()
	if !remote.closed {
		t.Fatal("remote conn was not closed on copy error")
	}
	if remote.closeWrites != 0 {
		t.Fatalf("expected full Close instead of CloseWrite on copy error, got %d CloseWrite calls", remote.closeWrites)
	}
}

type fakeDialClient struct {
	mu      sync.Mutex
	dialFn  func() (net.Conn, error)
	closed  bool
	closedC chan struct{}
}

func newFakeDialClient(dialFn func() (net.Conn, error)) *fakeDialClient {
	return &fakeDialClient{
		dialFn:  dialFn,
		closedC: make(chan struct{}),
	}
}

func (f *fakeDialClient) DialContext(ctx context.Context, network, addr string) (net.Conn, error) {
	return f.dialFn()
}

func (f *fakeDialClient) Close() error {
	f.mu.Lock()
	if !f.closed {
		f.closed = true
		close(f.closedC)
	}
	f.mu.Unlock()
	return nil
}

func (f *fakeDialClient) isClosed() bool {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.closed
}

func TestSoarDialerReclaimsDirtyClientWhenIdle(t *testing.T) {
	var created []*fakeDialClient
	var mu sync.Mutex
	dialer, err := newSoarDialer(func() (dialClient, error) {
		fc := newFakeDialClient(func() (net.Conn, error) {
			c1, c2 := net.Pipe()
			_ = c2.Close()
			return c1, nil
		})
		mu.Lock()
		created = append(created, fc)
		mu.Unlock()
		return fc, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.reclaimDelay = 40 * time.Millisecond

	conn, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	conn.(dirtyMarker).MarkDirty()
	_ = conn.Close()

	select {
	case <-created[0].closedC:
	case <-time.After(time.Second):
		t.Fatal("dirty idle soar client was not reclaimed within reclaimDelay")
	}

	conn2, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	_ = conn2.Close()

	mu.Lock()
	count := len(created)
	mu.Unlock()
	if count != 2 {
		t.Fatalf("expected fresh client after idle reclamation, got %d created", count)
	}
}

func TestSoarDialerRotatesOnTooManyStreamsAndDrainsLiveConns(t *testing.T) {
	var mu sync.Mutex
	var created []*fakeDialClient
	firstCalls := 0
	dialer, err := newSoarDialer(func() (dialClient, error) {
		mu.Lock()
		idx := len(created)
		mu.Unlock()
		var fc *fakeDialClient
		if idx == 0 {
			fc = newFakeDialClient(func() (net.Conn, error) {
				mu.Lock()
				firstCalls++
				call := firstCalls
				mu.Unlock()
				if call == 1 {
					c1, c2 := net.Pipe()
					go func() {
						_, _ = io.Copy(io.Discard, c2)
						_ = c2.Close()
					}()
					return c1, nil
				}
				return nil, errors.New("soar: too many streams")
			})
		} else {
			fc = newFakeDialClient(func() (net.Conn, error) {
				c1, c2 := net.Pipe()
				_ = c2.Close()
				return c1, nil
			})
		}
		mu.Lock()
		created = append(created, fc)
		mu.Unlock()
		return fc, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.maxStreams = 4

	// 1 live stream on client 0; remaining 3 slots simulated as leaked zombies.
	liveConn, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}

	// Next dial hits "too many streams" with active (1) < maxStreams (4) -> rotates to client 1.
	conn2, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatalf("expected transparent rotation on zombie stream exhaustion, got: %v", err)
	}
	_ = conn2.Close()

	if created[0].isClosed() {
		t.Fatal("retired client was closed while a live stream was still active")
	}

	// Closing the last live stream on client 0 drains and closes it immediately.
	_ = liveConn.Close()
	select {
	case <-created[0].closedC:
	case <-time.After(time.Second):
		t.Fatal("drained client was not closed after its last live stream ended")
	}
}

func TestSoarDialerDoesNotRotateWhenAllSlotsActive(t *testing.T) {
	createdCount := 0
	dialer, err := newSoarDialer(func() (dialClient, error) {
		createdCount++
		calls := 0
		return newFakeDialClient(func() (net.Conn, error) {
			calls++
			if calls <= 2 {
				c1, c2 := net.Pipe()
				_ = c2.Close()
				return c1, nil
			}
			return nil, errors.New("soar: too many streams")
		}), nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.maxStreams = 2

	c1, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	defer c1.Close()
	c2, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	defer c2.Close()

	if _, err := dialer.DialContext(context.Background(), "tcp", "example.com:443"); err == nil {
		t.Fatal("expected too many streams when all slots are genuinely active")
	}
	if createdCount != 1 {
		t.Fatalf("must not rotate when all slots are genuinely active, created=%d", createdCount)
	}
}

func TestSoarDialerForceClosesDrainingClientAfterTimeout(t *testing.T) {
	var mu sync.Mutex
	var created []*fakeDialClient
	firstCalls := 0
	dialer, err := newSoarDialer(func() (dialClient, error) {
		mu.Lock()
		idx := len(created)
		mu.Unlock()
		var fc *fakeDialClient
		if idx == 0 {
			fc = newFakeDialClient(func() (net.Conn, error) {
				mu.Lock()
				firstCalls++
				call := firstCalls
				mu.Unlock()
				if call == 1 {
					c1, c2 := net.Pipe()
					go func() {
						_, _ = io.Copy(io.Discard, c2)
						_ = c2.Close()
					}()
					return c1, nil
				}
				return nil, errors.New("soar: too many streams")
			})
		} else {
			fc = newFakeDialClient(func() (net.Conn, error) {
				c1, c2 := net.Pipe()
				_ = c2.Close()
				return c1, nil
			})
		}
		mu.Lock()
		created = append(created, fc)
		mu.Unlock()
		return fc, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.maxStreams = 4
	dialer.drainTimeout = 50 * time.Millisecond

	liveConn, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	defer liveConn.Close()

	conn2, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatalf("rotation failed: %v", err)
	}
	_ = conn2.Close()

	// Even while liveConn stays open, draining client 0 must be force-closed after drainTimeout.
	select {
	case <-created[0].closedC:
	case <-time.After(time.Second):
		t.Fatal("draining client was not force-closed after drainTimeout")
	}
}

func TestSoarDialerEvictsOldestDrainingClientAtCapacity(t *testing.T) {
	var mu sync.Mutex
	var created []*fakeDialClient
	dialer, err := newSoarDialer(func() (dialClient, error) {
		calls := 0
		var callMu sync.Mutex
		fc := newFakeDialClient(func() (net.Conn, error) {
			callMu.Lock()
			calls++
			c := calls
			callMu.Unlock()
			if c == 1 {
				c1, c2 := net.Pipe()
				go func() {
					_, _ = io.Copy(io.Discard, c2)
					_ = c2.Close()
				}()
				return c1, nil
			}
			return nil, errors.New("soar: too many streams")
		})
		mu.Lock()
		created = append(created, fc)
		mu.Unlock()
		return fc, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.maxStreams = 4
	dialer.maxDraining = 2
	dialer.drainTimeout = time.Hour

	// Open 4 streams sequentially; each client opens 1 live stream and then returns too many streams,
	// forcing rotations into draining (cap 2). The 3rd rotation must evict and close client 0.
	var conns []net.Conn
	for i := range 4 {
		c, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
		if err != nil {
			t.Fatalf("dial %d failed despite draining eviction: %v", i, err)
		}
		conns = append(conns, c)
		// Ensure monotonic retiredAt spacing across rotations.
		time.Sleep(time.Millisecond)
	}
	defer func() {
		for _, c := range conns {
			_ = c.Close()
		}
	}()

	mu.Lock()
	c0, c1, c2, c3 := created[0], created[1], created[2], created[3]
	mu.Unlock()

	if !c0.isClosed() {
		t.Fatal("oldest draining client 0 was not evicted when draining reached capacity")
	}
	if c1.isClosed() || c2.isClosed() || c3.isClosed() {
		t.Fatalf("newer clients should still be open: c1=%v c2=%v c3=%v", c1.isClosed(), c2.isClosed(), c3.isClosed())
	}
}

func TestSoarDialerConcurrentTooManyStreamsRetriesOnRotatedClient(t *testing.T) {
	var mu sync.Mutex
	var created []*fakeDialClient
	bothInDial := make(chan struct{}, 2)
	releaseDial := make(chan struct{})
	dialer, err := newSoarDialer(func() (dialClient, error) {
		mu.Lock()
		idx := len(created)
		mu.Unlock()
		var fc *fakeDialClient
		if idx == 0 {
			fc = newFakeDialClient(func() (net.Conn, error) {
				bothInDial <- struct{}{}
				<-releaseDial
				return nil, errors.New("soar: too many streams")
			})
		} else {
			fc = newFakeDialClient(func() (net.Conn, error) {
				c1, c2 := net.Pipe()
				_ = c2.Close()
				return c1, nil
			})
		}
		mu.Lock()
		created = append(created, fc)
		mu.Unlock()
		return fc, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.maxStreams = 4

	errs := make(chan error, 2)
	for range 2 {
		go func() {
			c, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
			if err == nil {
				_ = c.Close()
			}
			errs <- err
		}()
	}

	<-bothInDial
	<-bothInDial
	close(releaseDial)

	for i := range 2 {
		if err := <-errs; err != nil {
			t.Fatalf("concurrent dial %d failed instead of retrying on rotated client: %v", i, err)
		}
	}
}

func TestSoarDialerIgnoresStaleReclaimGeneration(t *testing.T) {
	var created []*fakeDialClient
	dialer, err := newSoarDialer(func() (dialClient, error) {
		fc := newFakeDialClient(func() (net.Conn, error) {
			c1, c2 := net.Pipe()
			_ = c2.Close()
			return c1, nil
		})
		created = append(created, fc)
		return fc, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.reclaimDelay = time.Hour

	conn, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	conn.(dirtyMarker).MarkDirty()
	_ = conn.Close()

	dialer.mu.Lock()
	mc := dialer.current
	staleGen := mc.reclaimGen
	dialer.mu.Unlock()

	// Another connection opens and closes, advancing reclaimGen.
	conn2, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	_ = conn2.Close()

	// Firing a stale timer callback must not close the active client.
	dialer.reclaimIfIdle(mc, staleGen)
	if created[0].isClosed() {
		t.Fatal("stale reclaim callback closed client after generation changed")
	}

	// Firing the current generation callback must reclaim the idle dirty client.
	dialer.mu.Lock()
	currentGen := mc.reclaimGen
	dialer.mu.Unlock()
	dialer.reclaimIfIdle(mc, currentGen)
	if !created[0].isClosed() {
		t.Fatal("current reclaim callback failed to close idle dirty client")
	}
}

func TestSoarDialerRetiredClientCannotOverwriteResolverCache(t *testing.T) {
	cachePath := filepath.Join(t.TempDir(), "resolvers.json")
	baseCache := &fileResolverCache{path: cachePath}

	var mu sync.Mutex
	var caches []*guardedResolverCache
	firstCalls := 0
	dialer, err := newSoarDialerWithCacheGuard(func(canStore func() bool) (dialClient, error) {
		mu.Lock()
		idx := len(caches)
		caches = append(caches, &guardedResolverCache{base: baseCache, allow: canStore})
		mu.Unlock()
		if idx == 0 {
			return newFakeDialClient(func() (net.Conn, error) {
				mu.Lock()
				firstCalls++
				call := firstCalls
				mu.Unlock()
				if call == 1 {
					c1, c2 := net.Pipe()
					go func() {
						_, _ = io.Copy(io.Discard, c2)
						_ = c2.Close()
					}()
					return c1, nil
				}
				return nil, errors.New("soar: too many streams")
			}), nil
		}
		return newFakeDialClient(func() (net.Conn, error) {
			c1, c2 := net.Pipe()
			_ = c2.Close()
			return c1, nil
		}), nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer dialer.Close()
	dialer.maxStreams = 4

	liveConn, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	defer liveConn.Close()

	// Trigger rotation so client 0 moves to draining while liveConn stays open.
	c2, err := dialer.DialContext(context.Background(), "tcp", "example.com:443")
	if err != nil {
		t.Fatal(err)
	}
	_ = c2.Close()

	mu.Lock()
	oldCache, newCache := caches[0], caches[1]
	mu.Unlock()

	newCache.Store([]string{"9.9.9.9:53"})
	oldCache.Store([]string{"1.1.1.1:53"})

	if got := baseCache.Load(); !slices.Equal(got, []string{"9.9.9.9:53"}) {
		t.Fatalf("draining client overwrote current client cache: got %v", got)
	}
}

type scriptedAcceptListener struct {
	mu      sync.Mutex
	conns   []net.Conn
	err     error
	closed  bool
	closedC chan struct{}
	addr    net.Addr
}

func (l *scriptedAcceptListener) Accept() (net.Conn, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if len(l.conns) > 0 {
		c := l.conns[0]
		l.conns = l.conns[1:]
		return c, nil
	}
	if l.closed {
		return nil, net.ErrClosed
	}
	return nil, l.err
}

func (l *scriptedAcceptListener) Close() error {
	l.mu.Lock()
	if !l.closed {
		l.closed = true
		close(l.closedC)
	}
	l.mu.Unlock()
	return nil
}

func (l *scriptedAcceptListener) Addr() net.Addr { return l.addr }

func TestSOCKS5ServeCancelsActiveHandlersOnFatalAcceptError(t *testing.T) {
	c1, c2 := net.Pipe()
	defer c2.Close()

	fatalErr := errors.New("accept: too many open files")
	ln := &scriptedAcceptListener{
		conns:   []net.Conn{c1},
		err:     fatalErr,
		closedC: make(chan struct{}),
		addr:    &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1), Port: 1},
	}

	srv := &socks5Server{
		username:         "u",
		password:         "p",
		handshakeTimeout: 10 * time.Second,
		dial: func(ctx context.Context, network, addr string) (net.Conn, error) {
			return nil, errors.New("unused")
		},
	}

	errCh := make(chan error, 1)
	go func() {
		errCh <- srv.serve(context.Background(), ln)
	}()

	select {
	case err := <-errCh:
		if !errors.Is(err, fatalErr) {
			t.Fatalf("expected fatal accept error %v, got %v", fatalErr, err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("serve hung waiting for active handler after fatal Accept error")
	}
	select {
	case <-ln.closedC:
	default:
		t.Fatal("listener was not closed on fatal Accept error")
	}
}

func TestSOCKS5HandleAbortsIdleHandshakeOnCancel(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithCancel(context.Background())
	srv := &socks5Server{
		username:         "u",
		password:         "p",
		handshakeTimeout: 15 * time.Second,
		dial: func(ctx context.Context, network, addr string) (net.Conn, error) {
			return nil, errors.New("unused")
		},
	}

	done := make(chan error, 1)
	go func() {
		done <- srv.serve(ctx, ln)
	}()

	idleConn, err := net.DialTimeout("tcp", ln.Addr().String(), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer idleConn.Close()

	// Give serve a moment to accept the idle connection without sending any SOCKS bytes.
	time.Sleep(50 * time.Millisecond)
	cancel()

	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("serve returned error on cancel: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("serve waited for handshakeTimeout instead of aborting idle client on cancel")
	}
}
