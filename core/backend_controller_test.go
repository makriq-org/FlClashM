package main

import (
	"bufio"
	"context"
	"core/backend"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestBackendActionPreservesJSONParams(t *testing.T) {
	var action Action
	if err := json.Unmarshal([]byte(`{"id":"native","method":"backend","data":{"apiVersion":1,"operationId":"native","method":"settings.patch","params":{"patch":{"unknown":9007199254740993}}}}`), &action); err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(action.Data)
	if err != nil {
		t.Fatal(err)
	}
	var request backend.Request
	if err = json.Unmarshal(raw, &request); err != nil {
		t.Fatal(err)
	}
	if string(request.Input) != `{"patch":{"unknown":9007199254740993}}` {
		t.Fatalf("native bridge changed params: %s", request.Input)
	}
}

func TestBackendHostIdentity(t *testing.T) {
	for _, test := range []struct {
		home, packageName string
		allowed           bool
	}{
		{"/data/user/0/com.makriq.flclash/files", "com.makriq.flclash", true},
		{"/data/user/0/com.makriq.flclash.dev/files", "com.makriq.flclash.dev", true},
		{"/data/user/0/com.makriq.flclash.backendtest/files", "com.makriq.flclash.backendtest", true},
		{"/data/user/0/com.makriq.flclash.backendcheck/files", "com.makriq.flclash.backendcheck", true},
		{"/data/user/0/com.makriq.flclash.rust/files", "com.makriq.flclash.rust", true},
		{"/data/user/0/com.makriq.flclash.rust.dev/files", "com.makriq.flclash.rust.dev", true},
		{"/data/user/0/com.makriq.flclash.rust.backendtest/files", "com.makriq.flclash.rust.backendtest", true},
		{"/data/user/0/com.makriq.flclash.rust.backendcheck/files", "com.makriq.flclash.rust.backendcheck", true},
		{"relative/files", "com.makriq.flclash", false},
		{"relative/files", "com.makriq.flclash.rust.dev", false},
		{"", "com.makriq.flclash.dev", false},
		{"/private/files", "com.makriq.flclash.other", false},
		{"/private/files", "com.makriq.flclash.dev.dev", false},
		{"/private/files", "com.makriq.flclash.backendtest.dev", false},
		{"/private/files", "com.makriq.flclash.rust.other", false},
		{"/private/files", "com.makriq.flclash.rust.dev.dev", false},
	} {
		if got := validBackendHost(test.home, test.packageName); got != test.allowed {
			t.Errorf("host %q / %q: allowed=%t, want %t", test.home, test.packageName, got, test.allowed)
		}
	}
}

func TestBackendTestSelfBypass(t *testing.T) {
	expected := strings.Join(allowedBackendPackages, ",")
	for _, pkg := range []string{"com.makriq.flclash.backendtest", "com.makriq.flclash.rust.dev"} {
		packages := backendSelfPackages(pkg)
		if strings.Join(packages, ",") != expected {
			t.Fatalf("package %q self bypass: %v", pkg, packages)
		}
	}
}

func TestAndroidInstallationsHaveDisjointTransportPorts(t *testing.T) {
	seen := map[int]bool{}
	expectedSelf := strings.Join(allowedBackendPackages, ",")
	for _, name := range allowedBackendPackages {
		offset := backendNodePortOffset(name)
		for port := 35000 + offset; port < 37056+offset; port++ {
			if port > 65535 {
				t.Fatalf("installation %q transport port %d exceeds 65535", name, port)
			}
			if seen[port] {
				t.Fatalf("installations share transport port %d", port)
			}
			seen[port] = true
		}
		if strings.Join(backendSelfPackages(name), ",") != expectedSelf {
			t.Fatal("installation can route a sibling transport back into its own VPN", name)
		}
	}
}

func TestControllerAuthenticatesBeforeCommandGate(t *testing.T) {
	var mutations atomic.Int32
	router := newEmbeddedControllerRouter(&ControllerConfig{Secret: "private-token"}, func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, request *http.Request) {
			if request.Method == "DELETE" {
				mutations.Add(1)
				w.WriteHeader(204)
				return
			}
			next.ServeHTTP(w, request)
		})
	})
	for _, test := range []struct {
		method, path, token string
		status              int
	}{
		{"DELETE", "/connections", "", 401},
		{"DELETE", "/connections", "wrong", 401},
		{"GET", "/version", "", 401},
		{"GET", "/version", "private-token", 200},
		{"DELETE", "/connections", "private-token", 204},
	} {
		request := httptest.NewRequest(test.method, test.path, nil)
		if test.token != "" {
			request.Header.Set("Authorization", "Bearer "+test.token)
		}
		response := httptest.NewRecorder()
		router.ServeHTTP(response, request)
		if response.Code != test.status {
			t.Fatalf("%s %s: %d, want %d", test.method, test.path, response.Code, test.status)
		}
	}
	if mutations.Load() != 1 {
		t.Fatal("unauthenticated mutation reached backend")
	}
}

func dialTestControllerWS(t *testing.T, serverURL, path string) (net.Conn, *bufio.Reader) {
	t.Helper()
	addr := strings.TrimPrefix(serverURL, "http://")
	conn, err := net.DialTimeout("tcp", addr, 2*time.Second)
	if err != nil {
		t.Fatalf("dial %s: %v", addr, err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	wsKey := base64.StdEncoding.EncodeToString([]byte("0123456789abcdef"))
	req := "GET " + path + " HTTP/1.1\r\n" +
		"Host: " + addr + "\r\n" +
		"Upgrade: websocket\r\n" +
		"Connection: Upgrade\r\n" +
		"Sec-WebSocket-Key: " + wsKey + "\r\n" +
		"Sec-WebSocket-Version: 13\r\n\r\n"
	if _, err := conn.Write([]byte(req)); err != nil {
		t.Fatalf("write upgrade: %v", err)
	}
	reader := bufio.NewReader(conn)
	statusLine, err := reader.ReadString('\n')
	if err != nil || !strings.Contains(statusLine, "101") {
		t.Fatalf("unexpected upgrade status for %s: %q err=%v", path, statusLine, err)
	}
	for {
		line, err := reader.ReadString('\n')
		if err != nil {
			t.Fatalf("read upgrade headers for %s: %v", path, err)
		}
		if line == "\r\n" {
			break
		}
	}
	return conn, reader
}

func readTestWSFrame(t *testing.T, conn net.Conn, reader *bufio.Reader) []byte {
	t.Helper()
	_ = conn.SetReadDeadline(time.Now().Add(2 * time.Second))
	var head [2]byte
	if _, err := io.ReadFull(reader, head[:]); err != nil {
		t.Fatalf("read ws frame head: %v", err)
	}
	length := int(head[1] & 0x7f)
	if length == 126 {
		var ext [2]byte
		if _, err := io.ReadFull(reader, ext[:]); err != nil {
			t.Fatalf("read ws 16-bit len: %v", err)
		}
		length = int(binary.BigEndian.Uint16(ext[:]))
	}
	payload := make([]byte, length)
	if _, err := io.ReadFull(reader, payload); err != nil {
		t.Fatalf("read ws payload: %v", err)
	}
	return payload
}

func TestControllerWebSocketStreamsEndpoints(t *testing.T) {
	router := newEmbeddedControllerRouter(&ControllerConfig{Secret: "tok"}, nil)
	server := httptest.NewServer(router)
	defer server.Close()

	for _, endpoint := range []struct {
		path string
		key  string
	}{
		{"/connections?token=tok&interval=100", "connections"},
		{"/traffic?token=tok", "up"},
		{"/memory?token=tok", "inuse"},
	} {
		conn, reader := dialTestControllerWS(t, server.URL, endpoint.path)
		frame := readTestWSFrame(t, conn, reader)
		var decoded map[string]any
		if err := json.Unmarshal(frame, &decoded); err != nil {
			t.Fatalf("%s invalid JSON frame %q: %v", endpoint.path, string(frame), err)
		}
		if _, ok := decoded[endpoint.key]; !ok {
			t.Fatalf("%s frame missing %q: %s", endpoint.path, endpoint.key, string(frame))
		}
		_ = conn.Close()
	}

	// Test /logs WebSocket streaming.
	conn, reader := dialTestControllerWS(t, server.URL, "/logs?token=tok&level=info")
	go func() {
		time.Sleep(30 * time.Millisecond)
		emitCoreLog(coreLogInfo, "ws-log-probe")
	}()
	frame := readTestWSFrame(t, conn, reader)
	var logEntry map[string]string
	if err := json.Unmarshal(frame, &logEntry); err != nil {
		t.Fatalf("/logs invalid JSON frame %q: %v", string(frame), err)
	}
	if logEntry["type"] != "info" || logEntry["payload"] != "ws-log-probe" {
		t.Fatalf("/logs frame = %+v, want info/ws-log-probe", logEntry)
	}

	// Closing the controller must immediately terminate open hijacked WebSocket streams.
	closeBackendController()
	_ = conn.SetReadDeadline(time.Now().Add(time.Second))
	var tail [1]byte
	if _, err := reader.Read(tail[:]); err == nil {
		t.Fatal("expected hijacked WebSocket connection to close after closeBackendController")
	}
}

func TestControllerWSRejectsUnmaskedAndOversizedControlFrames(t *testing.T) {
	router := newEmbeddedControllerRouter(&ControllerConfig{Secret: "tok"}, nil)
	server := httptest.NewServer(router)
	defer server.Close()

	assertClosedOrCloseFrame := func(label string, conn net.Conn, r *bufio.Reader) {
		t.Helper()
		_ = conn.SetReadDeadline(time.Now().Add(time.Second))
		var head [2]byte
		_, err := io.ReadFull(r, head[:])
		if err != nil {
			var netErr net.Error
			if errors.As(err, &netErr) && netErr.Timeout() {
				t.Fatalf("%s: timed out waiting for server to close WebSocket: %v", label, err)
			}
			if !errors.Is(err, io.EOF) && !errors.Is(err, io.ErrUnexpectedEOF) && !errors.Is(err, net.ErrClosed) {
				t.Fatalf("%s: unexpected read error: %v", label, err)
			}
			return
		}
		if (head[0] & 0x0f) != 0x8 {
			t.Fatalf("%s: expected close frame (0x8), got opcode 0x%x", label, head[0]&0x0f)
		}
	}

	// Unmasked client ping must close the connection per RFC 6455 section 5.1.
	conn, reader := dialTestControllerWS(t, server.URL, "/logs?token=tok")
	_, _ = conn.Write([]byte{0x89, 0x02, 'h', 'i'})
	assertClosedOrCloseFrame("unmasked frame", conn, reader)
	_ = conn.Close()

	// Oversized masked ping (>125 bytes) must close the connection per RFC 6455 section 5.5.
	conn2, reader2 := dialTestControllerWS(t, server.URL, "/logs?token=tok")
	oversized := make([]byte, 2+2+4+126)
	oversized[0] = 0x89
	oversized[1] = 0x80 | 126
	binary.BigEndian.PutUint16(oversized[2:4], 126)
	_, _ = conn2.Write(oversized)
	assertClosedOrCloseFrame("oversized control frame", conn2, reader2)
	_ = conn2.Close()

	// Concurrent closeControllerWebSockets epoch change rejects stale registration.
	epoch := controllerWSEpoch()
	closeControllerWebSockets()
	cancelledCtx, cancel := context.WithCancel(context.Background())
	cancel()
	if registerControllerWS(&controllerWSConn{}, epoch, context.Background()) {
		t.Fatal("expected stale epoch registration to be rejected")
	}
	if registerControllerWS(&controllerWSConn{}, controllerWSEpoch(), cancelledCtx) {
		t.Fatal("expected cancelled context registration to be rejected")
	}
}

func TestControllerProxyPathsHandleTrailingSlash(t *testing.T) {
	restore := setTestProxies(map[string]engineProxy{
		"Node A": &fakeEngineProxy{name: "Node A", kind: "Direct", delay: 42},
	})
	defer restore()

	router := newEmbeddedControllerRouter(&ControllerConfig{Secret: "tok"}, nil)
	for _, path := range []string{"/proxies/Node%20A/", "/proxies/Node%20A/delay/"} {
		req := httptest.NewRequest(http.MethodGet, path, nil)
		req.Header.Set("Authorization", "Bearer tok")
		rec := httptest.NewRecorder()
		router.ServeHTTP(rec, req)
		if rec.Code != http.StatusOK {
			t.Fatalf("GET %s: status=%d body=%s", path, rec.Code, rec.Body.String())
		}
	}
}

type fakeEngineProxy struct {
	name  string
	kind  string
	delay uint16
}

func (f *fakeEngineProxy) Name() string           { return f.name }
func (f *fakeEngineProxy) Type() string           { return f.kind }
func (f *fakeEngineProxy) Members() []engineProxy { return nil }
func (f *fakeEngineProxy) Pick() engineProxy      { return nil }
func (f *fakeEngineProxy) URLTest(context.Context, string, string) (uint16, error) {
	return f.delay, nil
}
