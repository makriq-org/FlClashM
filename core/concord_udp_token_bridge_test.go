package main

import (
	"bytes"
	"encoding/binary"
	"errors"
	"io"
	"net"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestUDPTokenBridgeAdaptsAuthenticatedSOCKS5UDP(t *testing.T) {
	const (
		user = "flclashm-svc"
		pass = "secret-pass"
	)

	// Fake ByeDPI upstream requiring RFC 1929 auth and 32-byte hex token on UDP.
	echo, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	defer echo.Close()
	echoAddr := echo.LocalAddr().(*net.UDPAddr)
	go func() {
		buf := make([]byte, 1024)
		n, addr, err := echo.ReadFromUDP(buf)
		if err == nil {
			_, _ = echo.WriteToUDP(buf[:n], addr)
		}
	}()

	upstreamLn, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer upstreamLn.Close()
	go func() {
		conn, err := upstreamLn.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		_ = conn.SetDeadline(time.Now().Add(5 * time.Second))

		// Auth handshake
		var head [2]byte
		if _, err := io.ReadFull(conn, head[:]); err != nil {
			return
		}
		methods := make([]byte, head[1])
		if _, err := io.ReadFull(conn, methods); err != nil {
			return
		}
		_, _ = conn.Write([]byte{0x05, 0x02})
		var authHead [2]byte
		if _, err := io.ReadFull(conn, authHead[:]); err != nil {
			return
		}
		u := make([]byte, authHead[1])
		_, _ = io.ReadFull(conn, u)
		var pLen [1]byte
		_, _ = io.ReadFull(conn, pLen[:])
		p := make([]byte, pLen[0])
		_, _ = io.ReadFull(conn, p)
		if string(u) != user || string(p) != pass {
			_, _ = conn.Write([]byte{0x01, 0x01})
			return
		}
		_, _ = conn.Write([]byte{0x01, 0x00})

		// Expect UDP ASSOCIATE with ATYP=3 (32-char hex token)
		var reqHead [4]byte
		if _, err := io.ReadFull(conn, reqHead[:]); err != nil {
			return
		}
		if reqHead[1] != 0x03 || reqHead[3] != 0x03 {
			return
		}
		var tLen [1]byte
		_, _ = io.ReadFull(conn, tLen[:])
		token := make([]byte, tLen[0])
		_, _ = io.ReadFull(conn, token)
		var portBuf [2]byte
		_, _ = io.ReadFull(conn, portBuf[:])

		relay, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
		if err != nil {
			return
		}
		defer relay.Close()
		rp := relay.LocalAddr().(*net.UDPAddr).Port
		_, _ = conn.Write([]byte{0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, byte(rp >> 8), byte(rp)})

		buf := make([]byte, 2048)
		_ = relay.SetDeadline(time.Now().Add(5 * time.Second))
		n, from, err := relay.ReadFromUDP(buf)
		if err != nil || n < len(token)+10 || !bytes.Equal(buf[:len(token)], token) {
			return
		}
		socksPkt := buf[len(token):n]
		destIP := net.IPv4(socksPkt[4], socksPkt[5], socksPkt[6], socksPkt[7])
		destPort := int(binary.BigEndian.Uint16(socksPkt[8:10]))
		payload := socksPkt[10:]

		out, err := net.DialUDP("udp4", nil, &net.UDPAddr{IP: destIP, Port: destPort})
		if err != nil {
			return
		}
		defer out.Close()
		_ = out.SetDeadline(time.Now().Add(5 * time.Second))
		_, _ = out.Write(payload)
		outBuf := make([]byte, 2048)
		rn, err := out.Read(outBuf)
		if err != nil {
			return
		}
		replyPkt := append([]byte(nil), token...)
		replyPkt = append(replyPkt, socksPkt[:10]...)
		replyPkt = append(replyPkt, outBuf[:rn]...)
		_, _ = relay.WriteToUDP(replyPkt, from)

		// Per RFC 1928, keep the TCP control connection open for the lifetime
		// of the UDP association until the client closes it.
		_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
		_, _ = io.Copy(io.Discard, conn)
	}()

	upstreamPort := upstreamLn.Addr().(*net.TCPAddr).Port
	bridge, err := startUDPTokenBridge("127.0.0.1", upstreamPort, user, pass)
	if err != nil {
		t.Fatal(err)
	}
	defer bridge.Close()

	// Act as Concord's standard RFC 1928/1929 SOCKS5 client (no token knowledge).
	ctrl, err := net.DialTimeout("tcp4", net.JoinHostPort("127.0.0.1", strconv.Itoa(bridge.Port())), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer ctrl.Close()
	_ = ctrl.SetDeadline(time.Now().Add(5 * time.Second))

	if err := socks5ClientAuth(ctrl, user, pass); err != nil {
		t.Fatalf("bridge auth failed: %v", err)
	}
	if _, err := ctrl.Write([]byte{0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0}); err != nil {
		t.Fatal(err)
	}
	replyBytes, relayAddr, err := readSOCKS5Reply(ctrl)
	if err != nil || replyBytes[1] != 0x00 || relayAddr == nil {
		t.Fatalf("bridge UDP ASSOCIATE failed: reply=%v relay=%v err=%v", replyBytes, relayAddr, err)
	}

	udpClient, err := net.DialUDP("udp4", nil, relayAddr)
	if err != nil {
		t.Fatal(err)
	}
	defer udpClient.Close()
	_ = udpClient.SetDeadline(time.Now().Add(5 * time.Second))

	wantPayload := []byte("UDP via ByeDPI")
	pkt := make([]byte, 10+len(wantPayload))
	pkt[3] = 1
	copy(pkt[4:8], echoAddr.IP.To4())
	binary.BigEndian.PutUint16(pkt[8:10], uint16(echoAddr.Port))
	copy(pkt[10:], wantPayload)

	if _, err := udpClient.Write(pkt); err != nil {
		t.Fatal(err)
	}
	resp := make([]byte, 256)
	n, err := udpClient.Read(resp)
	if err != nil {
		t.Fatalf("read UDP reply from bridge: %v", err)
	}
	if !bytes.Equal(resp[:n], pkt) {
		t.Fatalf("UDP reply mismatch: got %x, want %x", resp[:n], pkt)
	}
}

func TestUDPTokenBridgeValidationAndPacketChecks(t *testing.T) {
	if _, err := startUDPTokenBridge("127.0.0.1", 70000, "u", "p"); err == nil {
		t.Fatal("expected error for port > 65535")
	}
	if _, err := startUDPTokenBridge("127.0.0.1", 1080, strings.Repeat("u", 256), "p"); err == nil {
		t.Fatal("expected error for username > 255 bytes")
	}
	if _, err := startUDPTokenBridge("127.0.0.1", 1080, "u", strings.Repeat("p", 256)); err == nil {
		t.Fatal("expected error for password > 255 bytes")
	}

	validIPv4 := []byte{0, 0, 0, 1, 127, 0, 0, 1, 0, 53, 'h', 'i'}
	validIPv6 := append([]byte{0, 0, 0, 4}, make([]byte, 18)...)
	validDomain := []byte{0, 0, 0, 3, 7, 'a', '.', 'b', '.', 'c', 'o', 'm', 0, 53}
	for _, tc := range []struct {
		name string
		pkt  []byte
		want bool
	}{
		{"valid_ipv4", validIPv4, true},
		{"valid_ipv6", validIPv6, true},
		{"valid_domain", validDomain, true},
		{"short", []byte{0, 0, 0}, false},
		{"nonzero_rsv", []byte{1, 0, 0, 1, 127, 0, 0, 1, 0, 53}, false},
		{"nonzero_frag", []byte{0, 0, 1, 1, 127, 0, 0, 1, 0, 53}, false},
		{"short_ipv4", []byte{0, 0, 0, 1, 127, 0, 0, 1, 0}, false},
		{"short_ipv6", append([]byte{0, 0, 0, 4}, make([]byte, 17)...), false},
		{"empty_domain", []byte{0, 0, 0, 3, 0, 0, 53}, false},
		{"truncated_domain", []byte{0, 0, 0, 3, 5, 'a', 'b', 0, 53}, false},
		{"bad_atyp", []byte{0, 0, 0, 9, 0, 0, 0, 0, 0, 0}, false},
	} {
		if got := isValidSOCKS5UDPPacket(tc.pkt); got != tc.want {
			t.Errorf("isValidSOCKS5UDPPacket(%s) = %v, want %v", tc.name, got, tc.want)
		}
	}
}

func TestUDPTokenBridgeIdleTimeoutAndClientPinning(t *testing.T) {
	const (
		user = "flclashm-svc"
		pass = "test-pass"
	)

	upstreamLn, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer upstreamLn.Close()

	go func() {
		conn, err := upstreamLn.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		var head [2]byte
		if _, err := io.ReadFull(conn, head[:]); err != nil {
			return
		}
		methods := make([]byte, head[1])
		_, _ = io.ReadFull(conn, methods)
		_, _ = conn.Write([]byte{0x05, 0x02})
		var authHead [2]byte
		_, _ = io.ReadFull(conn, authHead[:])
		_, _ = io.ReadFull(conn, make([]byte, authHead[1]))
		var pLen [1]byte
		_, _ = io.ReadFull(conn, pLen[:])
		_, _ = io.ReadFull(conn, make([]byte, pLen[0]))
		_, _ = conn.Write([]byte{0x01, 0x00})

		_, _, err = readSOCKS5Request(conn)
		if err != nil {
			return
		}
		relay, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
		if err != nil {
			return
		}
		defer relay.Close()
		rp := relay.LocalAddr().(*net.UDPAddr).Port
		_, _ = conn.Write([]byte{0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, byte(rp >> 8), byte(rp)})
		_, _ = io.Copy(io.Discard, conn)
	}()

	bridge, err := startUDPTokenBridge("127.0.0.1", upstreamLn.Addr().(*net.TCPAddr).Port, user, pass)
	if err != nil {
		t.Fatal(err)
	}
	bridge.idleTimeout = 80 * time.Millisecond
	defer bridge.Close()

	ctrl, err := net.DialTimeout("tcp4", net.JoinHostPort("127.0.0.1", strconv.Itoa(bridge.Port())), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer ctrl.Close()
	if err := socks5ClientAuth(ctrl, user, pass); err != nil {
		t.Fatal(err)
	}
	if _, err := ctrl.Write([]byte{0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0}); err != nil {
		t.Fatal(err)
	}
	replyBytes, relayAddr, err := readSOCKS5Reply(ctrl)
	if err != nil || len(replyBytes) < 2 || replyBytes[1] != 0x00 || relayAddr == nil {
		t.Fatalf("UDP ASSOCIATE failed: reply=%v relay=%v err=%v", replyBytes, relayAddr, err)
	}

	// With no UDP traffic, the idle watchdog must close the control socket promptly.
	_ = ctrl.SetReadDeadline(time.Now().Add(time.Second))
	var b [1]byte
	_, err = ctrl.Read(b[:])
	if err == nil {
		t.Fatal("expected idle UDP association to close after idleTimeout")
	}
	var netErr net.Error
	if errors.As(err, &netErr) && netErr.Timeout() {
		t.Fatalf("timed out waiting for idle UDP association to close: %v", err)
	}
}
