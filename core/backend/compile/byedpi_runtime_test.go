package compile

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"testing"
	"time"
)

func byeDPITestStrategies() []string {
	strategies := []string{ByeDPIFallback}
	for _, line := range strings.Split(bundledStrategies, "\n") {
		line = strings.TrimSpace(line)
		if line != "" && !strings.HasPrefix(line, "#") {
			strategies = append(strategies, strings.ReplaceAll(line, "{sni}", "example.com"))
		}
	}
	return strategies
}

func TestByeDPIBundledStrategies(t *testing.T) {
	for i, strategy := range byeDPITestStrategies() {
		for _, context := range []string{"args", "strategy", "fallbackArgs"} {
			if _, err := CLIArguments(strategy, context); err != nil {
				t.Errorf("strategy %d (%s): %v", i, context, err)
			}
		}
	}
}

func TestByeDPIUpdatedControlOptionsRemainForbidden(t *testing.T) {
	for _, arg := range []string{"--tcp-timeout 1:2", "-T1", "--tls-timeout 1:2:3", "-W1", "--await-int 10", "-z10", "--rst", "-0"} {
		for _, context := range []string{"args", "strategy", "fallbackArgs"} {
			if _, err := CLIArguments(arg, context); err == nil || !strings.Contains(err.Error(), "forbidden") {
				t.Errorf("%s (%s): expected policy rejection, got %v", arg, context, err)
			}
		}
	}
	if _, err := CLIArguments("--timeout 1", "args"); err == nil {
		t.Fatal("removed timeout alias accepted")
	}
}

// tool/check_byedpi.sh supplies the exact pinned upstream source and host binary.
func TestByeDPIPinnedOptionContract(t *testing.T) {
	source := os.Getenv("BYEDPI_TEST_SOURCE")
	if source == "" {
		t.Skip("run tool/check_byedpi.sh for the pinned runtime contract")
	}
	body, err := os.ReadFile(filepath.Join(source, "main.c"))
	if err != nil {
		t.Fatal(err)
	}
	table := regexp.MustCompile(`(?s)const struct option options\[\] = \{(.*?)\n\};`).FindSubmatch(body)
	if len(table) != 2 {
		t.Fatal("upstream option table not found")
	}
	entries := regexp.MustCompile(`\{"([a-z0-9-]+)",\s*([01]),\s*0,\s*'(.)'\}`).FindAllSubmatch(table[1], -1)
	options := map[string]cliOption{}
	for _, option := range cliOptions {
		options[option.Long] = option
	}
	for _, entry := range entries {
		name := string(entry[1])
		option, ok := options[name]
		if !ok {
			t.Errorf("upstream option missing from policy: %s", name)
			continue
		}
		if option.Short != string(entry[3]) || (option.Kind != "none") != (string(entry[2]) == "1") {
			t.Errorf("option contract differs: %s", name)
		}
		delete(options, name)
	}
	for name := range options {
		t.Errorf("policy option absent upstream: %s", name)
	}
}

func TestByeDPIPinnedRuntimeStrategies(t *testing.T) {
	binary := os.Getenv("BYEDPI_TEST_BINARY")
	if binary == "" {
		t.Skip("run tool/check_byedpi.sh for real runtime strategy checks")
	}
	for i, strategy := range byeDPITestStrategies() {
		args, err := CLIArguments(strategy, "strategy")
		if err != nil {
			t.Fatal(err)
		}
		listener, err := net.Listen("tcp4", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		address := listener.Addr().String()
		_, port, _ := net.SplitHostPort(address)
		listener.Close()
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		cmd := exec.CommandContext(ctx, binary, append([]string{"--ip", "127.0.0.1", "--port", port}, args...)...)
		var output bytes.Buffer
		cmd.Stdout = &output
		cmd.Stderr = &output
		if err := cmd.Start(); err != nil {
			cancel()
			t.Fatal(err)
		}
		var conn net.Conn
		for ctx.Err() == nil {
			conn, err = net.DialTimeout("tcp4", address, 50*time.Millisecond)
			if err == nil {
				break
			}
			time.Sleep(10 * time.Millisecond)
		}
		if err == nil {
			conn.SetDeadline(time.Now().Add(time.Second))
			_, err = conn.Write([]byte{5, 1, 0})
			if err == nil {
				response := make([]byte, 2)
				_, err = io.ReadFull(conn, response)
				if err == nil && !bytes.Equal(response, []byte{5, 0}) {
					t.Errorf("strategy %d: bad SOCKS response %v", i, response)
				}
			}
			conn.Close()
		}
		cancel()
		cmd.Wait()
		if err != nil {
			t.Fatalf("strategy %d: %v\n%s", i, err, output.String())
		}
	}
}

func TestByeDPIPinnedRuntimeSOCKSAuthentication(t *testing.T) {
	executable := os.Getenv("BYEDPI_TEST_BINARY")
	if executable == "" {
		t.Skip("run tool/check_byedpi.sh for the pinned runtime contract")
	}
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	port := listener.Addr().(*net.TCPAddr).Port
	_ = listener.Close()

	credentials := filepath.Join(t.TempDir(), "auth.txt")
	username, password := strings.Repeat("u", 255), strings.Repeat("p", 255)
	if err = os.WriteFile(credentials, []byte(username+"\n"+password+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	cmd := exec.CommandContext(ctx, executable, "--ip", "127.0.0.1", "--port", strconv.Itoa(port), "--auth-file", credentials)
	var output bytes.Buffer
	cmd.Stdout = &output
	cmd.Stderr = &output
	if err = cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() {
		cancel()
		_ = cmd.Wait()
		if t.Failed() {
			t.Log(output.String())
		}
	}()

	var conn net.Conn
	for ctx.Err() == nil {
		conn, err = net.DialTimeout("tcp4", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), 50*time.Millisecond)
		if err == nil {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if conn == nil {
		t.Fatalf("listener did not start: %v", errors.Join(err, ctx.Err()))
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(time.Second))
	unauthenticated, err := net.DialTimeout("tcp4", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	_ = unauthenticated.SetDeadline(time.Now().Add(time.Second))
	if _, err = unauthenticated.Write([]byte{5, 1, 0}); err != nil {
		unauthenticated.Close()
		t.Fatal(err)
	}
	unauthenticatedResponse := make([]byte, 2)
	if _, err = io.ReadFull(unauthenticated, unauthenticatedResponse); err != nil || !bytes.Equal(unauthenticatedResponse, []byte{5, 255}) {
		unauthenticated.Close()
		t.Fatalf("unauthenticated SOCKS5 was accepted: response=%v err=%v", unauthenticatedResponse, err)
	}
	_ = unauthenticated.Close()
	writePartial := func(part []byte) {
		t.Helper()
		if _, err := conn.Write(part); err != nil {
			t.Fatal(err)
		}
		if err := conn.SetReadDeadline(time.Now().Add(50 * time.Millisecond)); err != nil {
			t.Fatal(err)
		}
		var b [1]byte
		if _, err := conn.Read(b[:]); !errors.Is(err, os.ErrDeadlineExceeded) {
			t.Fatalf("incomplete negotiation should wait for more data, got %v", err)
		}
		if err := conn.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
			t.Fatal(err)
		}
	}
	writePartial([]byte{5})
	writePartial([]byte{1})
	if _, err = conn.Write([]byte{2}); err != nil {
		t.Fatal(err)
	}
	response := make([]byte, 2)
	if _, err = io.ReadFull(conn, response); err != nil || !bytes.Equal(response, []byte{5, 2}) {
		t.Fatalf("SOCKS5 auth method response %v: %v", response, err)
	}
	request := append([]byte{1, byte(len(username))}, username...)
	request = append(request, byte(len(password)))
	request = append(request, password...)
	writePartial(request[:2])
	writePartial(request[2:4])
	writePartial(request[4 : len(request)-2])
	if _, err = conn.Write(request[len(request)-2:]); err != nil {
		t.Fatal(err)
	}
	if _, err = io.ReadFull(conn, response); err != nil || !bytes.Equal(response, []byte{1, 0}) {
		t.Fatalf("RFC 1929 response %v: %v", response, err)
	}
	t.Run("wrong password", func(t *testing.T) {
		rejected, err := net.DialTimeout("tcp4", conn.RemoteAddr().String(), time.Second)
		if err != nil {
			t.Fatal(err)
		}
		defer rejected.Close()
		_ = rejected.SetDeadline(time.Now().Add(time.Second))
		if _, err := rejected.Write([]byte{5, 1, 2}); err != nil {
			t.Fatal(err)
		}
		var response [2]byte
		if _, err := io.ReadFull(rejected, response[:]); err != nil || response != [2]byte{5, 2} {
			t.Fatalf("could not negotiate SOCKS5 authentication: %v, %v", response, err)
		}
		wrong := bytes.Clone(request)
		wrong[len(wrong)-1] = 'q'
		if _, err := rejected.Write(wrong); err != nil {
			t.Fatal(err)
		}
		if _, err := io.ReadFull(rejected, response[:]); err != nil || response != [2]byte{1, 1} {
			t.Fatalf("SOCKS5 did not reject the wrong password: %v, %v", response, err)
		}
		if _, err := rejected.Read(response[:]); !errors.Is(err, io.EOF) {
			t.Fatalf("SOCKS5 did not close after rejecting credentials: %v", err)
		}
	})
	token := strings.Repeat("a", 32)
	association := append([]byte{5, 3, 0, 3, byte(len(token))}, token...)
	association = append(association, 0, 0)
	writePartial(association[:4])
	writePartial(association[4:12])
	if _, err = conn.Write(association[12:]); err != nil {
		t.Fatal(err)
	}
	udpResponse := make([]byte, 10)
	if _, err = io.ReadFull(conn, udpResponse); err != nil || udpResponse[0] != 5 || udpResponse[1] != 0 {
		t.Fatalf("fragmented UDP ASSOCIATE failed: response=%v err=%v", udpResponse, err)
	}
	const payloadSize = 16 * 1024
	echo, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	defer echo.Close()
	dest := echo.LocalAddr().(*net.UDPAddr)
	t.Run("wrong UDP token", func(t *testing.T) {
		relay := &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: int(binary.BigEndian.Uint16(udpResponse[8:]))}
		client, err := net.DialUDP("udp4", nil, relay)
		if err != nil {
			t.Fatal(err)
		}
		defer client.Close()
		packet := encodeSOCKS5UDPv4(dest, []byte("fixture"))
		if _, err := client.Write(append([]byte(strings.Repeat("b", len(token))), packet...)); err != nil {
			t.Fatal(err)
		}
		var received [32]byte
		_ = echo.SetReadDeadline(time.Now().Add(100 * time.Millisecond))
		defer echo.SetReadDeadline(time.Time{})
		if _, _, err := echo.ReadFromUDP(received[:]); !errors.Is(err, os.ErrDeadlineExceeded) {
			t.Fatalf("UDP relay did not discard the wrong token: %v", err)
		}
		if _, err := client.Write(append([]byte(token), packet...)); err != nil {
			t.Fatal(err)
		}
		_ = echo.SetReadDeadline(time.Now().Add(time.Second))
		n, _, err := echo.ReadFromUDP(received[:])
		if err != nil || string(received[:n]) != "fixture" {
			t.Fatalf("same UDP session did not relay a valid packet: %v", err)
		}
	})
	echoResult := make(chan error, 1)
	go func() {
		var payload [payloadSize]byte
		n, from, err := echo.ReadFromUDP(payload[:])
		if err == nil {
			_, err = echo.WriteToUDP(payload[:n], from)
		}
		echoResult <- err
	}()
	payload := bytes.Repeat([]byte("ab"), payloadSize/2)
	got := roundTripAuthenticatedSOCKS5UDP(t, net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), username, password, dest, payload)
	if !bytes.Equal(got, payload) {
		t.Fatalf("authenticated UDP round trip got %d of %d bytes", len(got), len(payload))
	}
	if err := <-echoResult; err != nil {
		t.Fatal(err)
	}
}

func encodeSOCKS5UDPv4(dest *net.UDPAddr, payload []byte) []byte {
	ip4 := dest.IP.To4()
	packet := make([]byte, 10+len(payload))
	packet[3] = 1 // IPv4
	copy(packet[4:8], ip4)
	binary.BigEndian.PutUint16(packet[8:10], uint16(dest.Port))
	copy(packet[10:], payload)
	return packet
}

func roundTripAuthenticatedSOCKS5UDP(t *testing.T, serverAddr, username, password string, dest *net.UDPAddr, payload []byte) []byte {
	t.Helper()
	ctrl, err := net.DialTimeout("tcp4", serverAddr, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer ctrl.Close()
	_ = ctrl.SetDeadline(time.Now().Add(2 * time.Second))
	if _, err := ctrl.Write([]byte{5, 1, 2}); err != nil {
		t.Fatal(err)
	}
	var method [2]byte
	if _, err := io.ReadFull(ctrl, method[:]); err != nil || method != [2]byte{5, 2} {
		t.Fatalf("SOCKS5 method response %v: %v", method, err)
	}
	auth := append([]byte{1, byte(len(username))}, username...)
	auth = append(auth, byte(len(password)))
	auth = append(auth, password...)
	if _, err := ctrl.Write(auth); err != nil {
		t.Fatal(err)
	}
	var authResp [2]byte
	if _, err := io.ReadFull(ctrl, authResp[:]); err != nil || authResp != [2]byte{1, 0} {
		t.Fatalf("RFC 1929 auth response %v: %v", authResp, err)
	}
	var nonce [16]byte
	if _, err := rand.Read(nonce[:]); err != nil {
		t.Fatal(err)
	}
	token := hex.EncodeToString(nonce[:])
	assoc := append([]byte{5, 3, 0, 3, byte(len(token))}, token...)
	assoc = append(assoc, 0, 0)
	if _, err := ctrl.Write(assoc); err != nil {
		t.Fatal(err)
	}
	var assocResp [10]byte
	if _, err := io.ReadFull(ctrl, assocResp[:]); err != nil || assocResp[0] != 5 || assocResp[1] != 0 {
		t.Fatalf("UDP ASSOCIATE failed: %v %v", assocResp, err)
	}
	relay := &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: int(binary.BigEndian.Uint16(assocResp[8:]))}
	udpConn, err := net.DialUDP("udp4", nil, relay)
	if err != nil {
		t.Fatal(err)
	}
	defer udpConn.Close()
	_ = udpConn.SetDeadline(time.Now().Add(2 * time.Second))
	framed := append([]byte(token), encodeSOCKS5UDPv4(dest, payload)...)
	if _, err := udpConn.Write(framed); err != nil {
		t.Fatal(err)
	}
	buf := make([]byte, len(token)+10+len(payload)+64)
	n, err := udpConn.Read(buf)
	if err != nil {
		t.Fatal(err)
	}
	if n < len(token)+10 || string(buf[:len(token)]) != token {
		t.Fatalf("invalid token prefix in UDP reply: len=%d", n)
	}
	return append([]byte(nil), buf[len(token)+10:n]...)
}
