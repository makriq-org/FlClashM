package main

import (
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

// udpTokenBridge adapts Concord's standard RFC 1928/1929 SOCKS5 outbound to
// FlClashM's embedded external transports (e.g. ByeDPI) that require a
// per-association 32-char hex UDP token (`flclashm-udp-token`) on loopback.
type udpTokenBridge struct {
	ln       net.Listener
	upstream string
	user     string
	pass     string

	closed atomic.Bool
	mu     sync.Mutex
	conns  map[io.Closer]struct{}
}

func startUDPTokenBridge(upstreamHost string, upstreamPort int, user, pass string) (*udpTokenBridge, error) {
	if upstreamHost != "127.0.0.1" || upstreamPort <= 0 || user == "" || pass == "" {
		return nil, errors.New("authenticated UDP token bridge requires authenticated IPv4 loopback upstream")
	}
	ln, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	b := &udpTokenBridge{
		ln:       ln,
		upstream: net.JoinHostPort(upstreamHost, strconv.Itoa(upstreamPort)),
		user:     user,
		pass:     pass,
		conns:    make(map[io.Closer]struct{}),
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

	upstream, err := net.DialTimeout("tcp4", b.upstream, 5*time.Second)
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
		if err != nil || len(replyBytes) < 2 || replyBytes[1] != 0x00 || relayAddr == nil {
			_, _ = client.Write([]byte{0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
			return
		}

		clientUDP, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
		if err != nil {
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

		done := make(chan struct{})
		closeAll := sync.OnceFunc(func() {
			close(done)
			_ = clientUDP.Close()
			_ = upstreamUDP.Close()
			_ = client.Close()
			_ = upstream.Close()
		})

		var wg sync.WaitGroup
		wg.Add(4)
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
		// Client UDP -> Upstream ByeDPI UDP (prepend token).
		go func() {
			defer wg.Done()
			defer closeAll()
			buf := make([]byte, 65535)
			framed := make([]byte, len(tokenBytes)+65535)
			copy(framed, tokenBytes)
			for {
				n, addr, err := clientUDP.ReadFromUDP(buf)
				if err != nil {
					return
				}
				if addr == nil || !addr.IP.IsLoopback() {
					continue
				}
				clientAddrMu.Lock()
				clientAddr = addr
				clientAddrMu.Unlock()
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
				clientAddrMu.RLock()
				dest := clientAddr
				clientAddrMu.RUnlock()
				if dest == nil {
					continue
				}
				if _, err := clientUDP.WriteToUDP(buf[len(tokenBytes):n], dest); err != nil {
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
		relay = &net.UDPAddr{IP: ip, Port: int(binary.BigEndian.Uint16(rest[16:18]))}
	case 0x03:
		var l [1]byte
		if _, err := io.ReadFull(r, l[:]); err != nil {
			return nil, nil, err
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
