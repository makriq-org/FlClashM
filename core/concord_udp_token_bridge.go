package main

import (
	"context"
	"crypto/rand"
	"crypto/subtle"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"io"
	"net"
	"strconv"
	"sync"
	"sync/atomic"
	"time"
)

const (
	defaultUDPBridgeIdleTimeout = 5 * time.Minute
	maxIPv4UDPPayload           = 65507
)

// udpTokenBridge adapts Concord's standard RFC 1928/1929 SOCKS5 outbound to
// FlClashM's embedded external transports (e.g. ByeDPI) that require a
// per-association 32-char hex UDP token (`flclashm-udp-token`) on loopback.
type udpTokenBridge struct {
	ln          net.Listener
	upstream    string
	user        string
	pass        string
	idleTimeout time.Duration

	ctx    context.Context
	cancel context.CancelFunc

	closed atomic.Bool
	mu     sync.Mutex
	conns  map[io.Closer]struct{}
}

func startUDPTokenBridge(upstreamHost string, upstreamPort int, user, pass string) (*udpTokenBridge, error) {
	if upstreamHost != "127.0.0.1" || upstreamPort <= 0 || upstreamPort > 65535 || user == "" || pass == "" || len(user) > 255 || len(pass) > 255 {
		return nil, errors.New("authenticated UDP token bridge requires authenticated IPv4 loopback upstream")
	}
	ln, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithCancel(context.Background())
	b := &udpTokenBridge{
		ln:          ln,
		upstream:    net.JoinHostPort(upstreamHost, strconv.Itoa(upstreamPort)),
		user:        user,
		pass:        pass,
		idleTimeout: defaultUDPBridgeIdleTimeout,
		ctx:         ctx,
		cancel:      cancel,
		conns:       make(map[io.Closer]struct{}),
	}
	go b.serve()
	return b, nil
}

func (b *udpTokenBridge) Port() int {
	if b == nil || b.ln == nil {
		return 0
	}
	addr, ok := b.ln.Addr().(*net.TCPAddr)
	if !ok {
		return 0
	}
	return addr.Port
}

func (b *udpTokenBridge) track(c io.Closer) bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed.Load() {
		return false
	}
	b.conns[c] = struct{}{}
	return true
}

func (b *udpTokenBridge) untrack(c io.Closer) {
	b.mu.Lock()
	delete(b.conns, c)
	b.mu.Unlock()
}

func (b *udpTokenBridge) Close() {
	if b == nil || !b.closed.CompareAndSwap(false, true) {
		return
	}
	if b.cancel != nil {
		b.cancel()
	}
	_ = b.ln.Close()
	b.mu.Lock()
	active := make([]io.Closer, 0, len(b.conns))
	for c := range b.conns {
		active = append(active, c)
	}
	b.conns = make(map[io.Closer]struct{})
	b.mu.Unlock()
	for _, c := range active {
		_ = c.Close()
	}
}

func (b *udpTokenBridge) serve() {
	for {
		conn, err := b.ln.Accept()
		if err != nil {
			return
		}
		if !b.track(conn) {
			_ = conn.Close()
			return
		}
		go func(c net.Conn) {
			defer func() {
				b.untrack(c)
				_ = c.Close()
			}()
			b.handleConn(c)
		}(conn)
	}
}

func (b *udpTokenBridge) handleConn(client net.Conn) {
	_ = client.SetDeadline(time.Now().Add(10 * time.Second))
	if err := b.authenticateClient(client); err != nil {
		return
	}
	cmd, reqBytes, err := readSOCKS5Request(client)
	if err != nil {
		return
	}

	upstream, err := (&net.Dialer{Timeout: 5 * time.Second}).DialContext(b.ctx, "tcp4", b.upstream)
	if err != nil {
		_, _ = client.Write([]byte{0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
		return
	}
	if !b.track(upstream) {
		_ = upstream.Close()
		return
	}
	defer func() {
		b.untrack(upstream)
		_ = upstream.Close()
	}()

	_ = upstream.SetDeadline(time.Now().Add(10 * time.Second))
	if err := socks5ClientAuth(upstream, b.user, b.pass); err != nil {
		_, _ = client.Write([]byte{0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
		return
	}

	switch cmd {
	case 0x01: // TCP CONNECT
		if _, err := upstream.Write(reqBytes); err != nil {
			return
		}
		replyBytes, _, err := readSOCKS5Reply(upstream)
		if err != nil {
			return
		}
		if _, err := client.Write(replyBytes); err != nil {
			return
		}
		_ = client.SetDeadline(time.Time{})
		_ = upstream.SetDeadline(time.Time{})
		var wg sync.WaitGroup
		wg.Add(2)
		go func() {
			defer wg.Done()
			_, _ = io.Copy(upstream, client)
			if tc, ok := upstream.(*net.TCPConn); ok {
				_ = tc.CloseWrite()
			}
		}()
		go func() {
			defer wg.Done()
			_, _ = io.Copy(client, upstream)
			if tc, ok := client.(*net.TCPConn); ok {
				_ = tc.CloseWrite()
			}
		}()
		wg.Wait()

	case 0x03: // UDP ASSOCIATE with flclashm-udp-token
		var nonce [16]byte
		if _, err := rand.Read(nonce[:]); err != nil {
			return
		}
		token := hex.EncodeToString(nonce[:])
		tokenBytes := []byte(token)

		assoc := make([]byte, 0, 7+len(tokenBytes))
		assoc = append(assoc, 0x05, 0x03, 0x00, 0x03, byte(len(tokenBytes)))
		assoc = append(assoc, tokenBytes...)
		assoc = append(assoc, 0x00, 0x00)
		if _, err := upstream.Write(assoc); err != nil {
			return
		}
		replyBytes, relayAddr, err := readSOCKS5Reply(upstream)
		if err != nil || len(replyBytes) < 2 || replyBytes[1] != 0x00 ||
			relayAddr == nil || relayAddr.Port <= 0 || relayAddr.Port > 65535 ||
			relayAddr.IP == nil || !relayAddr.IP.IsLoopback() || relayAddr.IP.To4() == nil {
			_, _ = client.Write([]byte{0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
			return
		}

		expectedClientPort := socks5RequestUDPEndpointPort(reqBytes)

		clientUDP, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
		if err != nil {
			_, _ = client.Write([]byte{0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
			return
		}
		if !b.track(clientUDP) {
			_ = clientUDP.Close()
			return
		}
		defer func() {
			b.untrack(clientUDP)
			_ = clientUDP.Close()
		}()

		upstreamUDP, err := net.DialUDP("udp4", nil, relayAddr)
		if err != nil {
			_, _ = client.Write([]byte{0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
			return
		}
		if !b.track(upstreamUDP) {
			_ = upstreamUDP.Close()
			return
		}
		defer func() {
			b.untrack(upstreamUDP)
			_ = upstreamUDP.Close()
		}()

		localPort := clientUDP.LocalAddr().(*net.UDPAddr).Port
		clientReply := []byte{
			0x05, 0x00, 0x00, 0x01,
			127, 0, 0, 1,
			byte(localPort >> 8), byte(localPort),
		}
		if _, err := client.Write(clientReply); err != nil {
			return
		}
		_ = client.SetDeadline(time.Time{})
		_ = upstream.SetDeadline(time.Time{})

		var clientAddrMu sync.RWMutex
		var clientAddr *net.UDPAddr

		idleTimeout := b.idleTimeout
		if idleTimeout <= 0 {
			idleTimeout = defaultUDPBridgeIdleTimeout
		}
		assocStart := time.Now()
		var lastActivityNs atomic.Int64
		touch := func() {
			lastActivityNs.Store(int64(time.Since(assocStart)))
		}

		assocDone := make(chan struct{})
		closeAll := sync.OnceFunc(func() {
			close(assocDone)
			_ = clientUDP.Close()
			_ = upstreamUDP.Close()
			_ = client.Close()
			_ = upstream.Close()
		})

		var wg sync.WaitGroup
		wg.Add(5)
		// Idle watchdog: reclaim abandoned UDP associations if no packets flow.
		go func() {
			defer wg.Done()
			checkEvery := min(idleTimeout/2, 15*time.Second)
			if checkEvery < 10*time.Millisecond {
				checkEvery = 10 * time.Millisecond
			}
			ticker := time.NewTicker(checkEvery)
			defer ticker.Stop()
			for {
				select {
				case <-assocDone:
					return
				case <-ticker.C:
					if time.Since(assocStart)-time.Duration(lastActivityNs.Load()) >= idleTimeout {
						closeAll()
						return
					}
				}
			}
		}()
		// Control plane watchers: close UDP association when either TCP control socket ends.
		go func() {
			defer wg.Done()
			defer closeAll()
			_, _ = io.Copy(io.Discard, client)
		}()
		go func() {
			defer wg.Done()
			defer closeAll()
			_, _ = io.Copy(io.Discard, upstream)
		}()
		// Client UDP -> Upstream ByeDPI UDP (validate SOCKS5 UDP header and prepend token).
		go func() {
			defer wg.Done()
			defer closeAll()
			maxClientPayload := maxIPv4UDPPayload - len(tokenBytes)
			buf := make([]byte, 65535)
			framed := make([]byte, len(tokenBytes)+maxClientPayload)
			copy(framed, tokenBytes)
			for {
				n, addr, err := clientUDP.ReadFromUDP(buf)
				if err != nil {
					return
				}
				if addr == nil || !addr.IP.IsLoopback() {
					continue
				}
				if expectedClientPort != 0 && addr.Port != expectedClientPort {
					continue
				}
				if n > maxClientPayload || !isValidSOCKS5UDPPacket(buf[:n]) {
					continue
				}
				clientAddrMu.Lock()
				if clientAddr == nil {
					clientAddr = &net.UDPAddr{IP: append(net.IP(nil), addr.IP...), Port: addr.Port}
				} else if clientAddr.Port != addr.Port || !clientAddr.IP.Equal(addr.IP) {
					clientAddrMu.Unlock()
					continue
				}
				clientAddrMu.Unlock()
				touch()
				copy(framed[len(tokenBytes):], buf[:n])
				if _, err := upstreamUDP.Write(framed[:len(tokenBytes)+n]); err != nil {
					return
				}
			}
		}()
		// Upstream ByeDPI UDP -> Client UDP (verify and strip token).
		go func() {
			defer wg.Done()
			defer closeAll()
			buf := make([]byte, len(tokenBytes)+65535)
			for {
				n, err := upstreamUDP.Read(buf)
				if err != nil {
					return
				}
				if n < len(tokenBytes) || subtle.ConstantTimeCompare(buf[:len(tokenBytes)], tokenBytes) != 1 {
					continue
				}
				payload := buf[len(tokenBytes):n]
				if !isValidSOCKS5UDPPacket(payload) {
					continue
				}
				clientAddrMu.RLock()
				dest := clientAddr
				clientAddrMu.RUnlock()
				if dest == nil {
					continue
				}
				touch()
				if _, err := clientUDP.WriteToUDP(payload, dest); err != nil {
					return
				}
			}
		}()
		wg.Wait()

	default:
		_, _ = client.Write([]byte{0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
	}
}

func (b *udpTokenBridge) authenticateClient(conn net.Conn) error {
	var head [2]byte
	if _, err := io.ReadFull(conn, head[:]); err != nil {
		return err
	}
	if head[0] != 0x05 || head[1] == 0 {
		return errors.New("invalid socks5 greeting")
	}
	methods := make([]byte, head[1])
	if _, err := io.ReadFull(conn, methods); err != nil {
		return err
	}
	hasUserPass := false
	for _, m := range methods {
		if m == 0x02 {
			hasUserPass = true
			break
		}
	}
	if !hasUserPass {
		_, _ = conn.Write([]byte{0x05, 0xff})
		return errors.New("username/password auth required")
	}
	if _, err := conn.Write([]byte{0x05, 0x02}); err != nil {
		return err
	}
	var authHead [2]byte
	if _, err := io.ReadFull(conn, authHead[:]); err != nil {
		return err
	}
	if authHead[0] != 0x01 {
		_, _ = conn.Write([]byte{0x01, 0x01})
		return errors.New("invalid auth version")
	}
	userBuf := make([]byte, authHead[1])
	if _, err := io.ReadFull(conn, userBuf); err != nil {
		return err
	}
	var pLen [1]byte
	if _, err := io.ReadFull(conn, pLen[:]); err != nil {
		return err
	}
	passBuf := make([]byte, pLen[0])
	if _, err := io.ReadFull(conn, passBuf); err != nil {
		return err
	}
	userOK := subtle.ConstantTimeCompare(userBuf, []byte(b.user)) == 1
	passOK := subtle.ConstantTimeCompare(passBuf, []byte(b.pass)) == 1
	if !userOK || !passOK {
		_, _ = conn.Write([]byte{0x01, 0x01})
		return errors.New("invalid credentials")
	}
	_, err := conn.Write([]byte{0x01, 0x00})
	return err
}

func socks5ClientAuth(conn net.Conn, user, pass string) error {
	if _, err := conn.Write([]byte{0x05, 0x01, 0x02}); err != nil {
		return err
	}
	var method [2]byte
	if _, err := io.ReadFull(conn, method[:]); err != nil || method != [2]byte{0x05, 0x02} {
		return errors.New("upstream rejected auth method")
	}
	auth := make([]byte, 0, 3+len(user)+len(pass))
	auth = append(auth, 0x01, byte(len(user)))
	auth = append(auth, user...)
	auth = append(auth, byte(len(pass)))
	auth = append(auth, pass...)
	if _, err := conn.Write(auth); err != nil {
		return err
	}
	var resp [2]byte
	if _, err := io.ReadFull(conn, resp[:]); err != nil || resp != [2]byte{0x01, 0x00} {
		return errors.New("upstream auth failed")
	}
	return nil
}

func readSOCKS5Request(r io.Reader) (byte, []byte, error) {
	var head [4]byte
	if _, err := io.ReadFull(r, head[:]); err != nil {
		return 0, nil, err
	}
	if head[0] != 0x05 {
		return 0, nil, errors.New("invalid socks5 request version")
	}
	raw := append([]byte(nil), head[:]...)
	switch head[3] {
	case 0x01:
		var rest [6]byte
		if _, err := io.ReadFull(r, rest[:]); err != nil {
			return 0, nil, err
		}
		raw = append(raw, rest[:]...)
	case 0x04:
		var rest [18]byte
		if _, err := io.ReadFull(r, rest[:]); err != nil {
			return 0, nil, err
		}
		raw = append(raw, rest[:]...)
	case 0x03:
		var l [1]byte
		if _, err := io.ReadFull(r, l[:]); err != nil {
			return 0, nil, err
		}
		if l[0] == 0 {
			return 0, nil, errors.New("empty domain name in socks5 request")
		}
		rest := make([]byte, int(l[0])+2)
		if _, err := io.ReadFull(r, rest); err != nil {
			return 0, nil, err
		}
		raw = append(raw, l[0])
		raw = append(raw, rest...)
	default:
		return 0, nil, errors.New("unsupported address type")
	}
	return head[1], raw, nil
}

func readSOCKS5Reply(r io.Reader) ([]byte, *net.UDPAddr, error) {
	var head [4]byte
	if _, err := io.ReadFull(r, head[:]); err != nil {
		return nil, nil, err
	}
	if head[0] != 0x05 {
		return nil, nil, errors.New("invalid socks5 reply version")
	}
	raw := append([]byte(nil), head[:]...)
	var relay *net.UDPAddr
	switch head[3] {
	case 0x01:
		var rest [6]byte
		if _, err := io.ReadFull(r, rest[:]); err != nil {
			return nil, nil, err
		}
		raw = append(raw, rest[:]...)
		ip := net.IPv4(rest[0], rest[1], rest[2], rest[3])
		if ip.IsUnspecified() {
			ip = net.IPv4(127, 0, 0, 1)
		}
		relay = &net.UDPAddr{IP: ip, Port: int(binary.BigEndian.Uint16(rest[4:6]))}
	case 0x04:
		var rest [18]byte
		if _, err := io.ReadFull(r, rest[:]); err != nil {
			return nil, nil, err
		}
		raw = append(raw, rest[:]...)
		ip := net.IP(append([]byte(nil), rest[:16]...))
		if ip.IsUnspecified() {
			ip = net.IPv6loopback
		}
		relay = &net.UDPAddr{IP: ip, Port: int(binary.BigEndian.Uint16(rest[16:18]))}
	case 0x03:
		var l [1]byte
		if _, err := io.ReadFull(r, l[:]); err != nil {
			return nil, nil, err
		}
		if l[0] == 0 {
			return nil, nil, errors.New("empty domain name in socks5 reply")
		}
		rest := make([]byte, int(l[0])+2)
		if _, err := io.ReadFull(r, rest); err != nil {
			return nil, nil, err
		}
		raw = append(raw, l[0])
		raw = append(raw, rest...)
	default:
		return nil, nil, errors.New("unsupported reply address type")
	}
	return raw, relay, nil
}

func socks5RequestUDPEndpointPort(req []byte) int {
	if len(req) < 6 {
		return 0
	}
	return int(binary.BigEndian.Uint16(req[len(req)-2:]))
}

// isValidSOCKS5UDPPacket checks RFC 1928 section 7 UDP request header framing
// (RSV=0x0000, FRAG=0x00, ATYP in {IPv4, Domain, IPv6} with complete header).
func isValidSOCKS5UDPPacket(pkt []byte) bool {
	if len(pkt) < 4 || pkt[0] != 0x00 || pkt[1] != 0x00 || pkt[2] != 0x00 {
		return false
	}
	switch pkt[3] {
	case 0x01: // IPv4: 4 + 4 + 2
		return len(pkt) >= 10
	case 0x04: // IPv6: 4 + 16 + 2
		return len(pkt) >= 22
	case 0x03: // Domain: 4 + 1 + domainLen + 2
		if len(pkt) < 7 {
			return false
		}
		domainLen := int(pkt[4])
		return domainLen > 0 && len(pkt) >= 4+1+domainLen+2
	default:
		return false
	}
}
