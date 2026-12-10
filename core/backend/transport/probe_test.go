package transport

import (
	"context"
	"crypto/x509"
	"encoding/binary"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"core/backend"
	"core/backend/netpolicy"
	"github.com/miekg/dns"
)

func testSOCKS(t *testing.T, target string, seen chan<- string, requireAuth bool) (string, int) {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { listener.Close() })
	go func() {
		for {
			connection, err := listener.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				_ = c.SetDeadline(time.Now().Add(5 * time.Second))
				header := make([]byte, 2)
				if _, err := io.ReadFull(c, header); err != nil {
					return
				}
				methods := make([]byte, int(header[1]))
				if _, err = io.ReadFull(c, methods); err != nil {
					return
				}
				method := byte(255)
				for _, candidate := range methods {
					if candidate == 2 {
						method = 2
						break
					}
					if candidate == 0 && !requireAuth {
						method = 0
					}
				}
				_, _ = c.Write([]byte{5, method})
				if method == 255 {
					return
				}
				if method == 2 {
					var authHeader [2]byte
					if _, err = io.ReadFull(c, authHeader[:]); err != nil || authHeader[0] != 1 {
						return
					}
					user := make([]byte, int(authHeader[1]))
					if _, err = io.ReadFull(c, user); err != nil {
						return
					}
					var passLength [1]byte
					if _, err = io.ReadFull(c, passLength[:]); err != nil {
						return
					}
					password := make([]byte, int(passLength[0]))
					if _, err = io.ReadFull(c, password); err != nil {
						return
					}
					authStatus := byte(1)
					if string(user) == "service-user" && string(password) == "service-password" {
						authStatus = 0
					}
					if _, err = c.Write([]byte{1, authStatus}); err != nil || authStatus != 0 {
						return
					}
				}
				request := make([]byte, 4)
				if _, err = io.ReadFull(c, request); err != nil {
					return
				}
				host := ""
				switch request[3] {
				case 1:
					raw := make([]byte, 4)
					if _, err = io.ReadFull(c, raw); err != nil {
						return
					}
					host = net.IP(raw).String()
				case 4:
					raw := make([]byte, 16)
					if _, err = io.ReadFull(c, raw); err != nil {
						return
					}
					host = net.IP(raw).String()
				case 3:
					raw := []byte{0}
					if _, err = io.ReadFull(c, raw); err != nil {
						return
					}
					name := make([]byte, int(raw[0]))
					if _, err = io.ReadFull(c, name); err != nil {
						return
					}
					host = string(name)
				default:
					return
				}
				port := make([]byte, 2)
				if _, err = io.ReadFull(c, port); err != nil {
					return
				}
				seen <- net.JoinHostPort(host, strconv.Itoa(int(binary.BigEndian.Uint16(port))))
				remote, err := net.DialTimeout("tcp", target, time.Second)
				if err != nil {
					return
				}
				defer remote.Close()
				_, _ = c.Write([]byte{5, 0, 0, 1, 127, 0, 0, 1, 0, 0})
				go func() { _, _ = io.Copy(remote, c); remote.Close() }()
				_, _ = io.Copy(c, remote)
			}(connection)
		}
	}()
	addr := listener.Addr().(*net.TCPAddr)
	return "127.0.0.1", addr.Port
}

func TestSOCKSProbeUsesServiceCredentials(t *testing.T) {
	origin := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodHead {
			t.Errorf("probe changed HTTP method: %s", r.Method)
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer origin.Close()
	probes := make(chan string, 1)
	host, port := testSOCKS(t, origin.Listener.Addr().String(), probes, true)
	request := backend.NodeProbe{
		ID:       "node",
		Host:     host,
		Port:     port,
		URL:      "http://example.com/check",
		Resolver: "system",
		Username: "service-user",
		Password: "service-password",
	}
	adapter := ProcessAdapter{Prober: &SOCKSProbe{}, processes: map[string]*process{
		request.ID: {address: net.JoinHostPort(host, strconv.Itoa(port)), done: make(chan struct{})},
	}}
	passed, err := adapter.Probe(context.Background(), request)
	if err != nil || !passed {
		t.Fatalf("authenticated SOCKS probe: passed=%v err=%v", passed, err)
	}
	if target := <-probes; target != "example.com:80" {
		t.Fatalf("SOCKS target %q", target)
	}
}

func TestSOCKSProbeStopsWritingWhenLaunchExits(t *testing.T) {
	done := make(chan struct{})
	const address = "127.0.0.1:1080"
	adapter := ProcessAdapter{processes: map[string]*process{"node": {address: address, done: done}}}
	check, err := adapter.watchProcess("node", address)
	if err != nil {
		t.Fatal(err)
	}
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	close(done)
	if err := client.SetWriteDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	n, err := (&processConn{Conn: client, check: check}).Write([]byte{1, 1, 'u', 1, 'p'})
	if n != 0 || err == nil || err.Error() != "external process exited" {
		t.Fatalf("write was not fenced by the process exit: wrote %d, err %v", n, err)
	}
}

func TestSOCKSProbeTLSDoHAndDomainFallback(t *testing.T) {
	var originRequests atomic.Int32
	origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		originRequests.Add(1)
		if r.Method != http.MethodHead {
			t.Error("probe changed HTTP method")
		}
		w.WriteHeader(503)
	}))
	defer origin.Close()
	var dnsMode atomic.Int32
	var dnsRequests atomic.Int32
	doh := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		dnsRequests.Add(1)
		if dnsMode.Load() == 1 {
			w.WriteHeader(503)
			return
		}
		body, _ := io.ReadAll(r.Body)
		question := new(dns.Msg)
		if question.Unpack(body) != nil {
			w.WriteHeader(400)
			return
		}
		answer := new(dns.Msg)
		answer.SetReply(question)
		address := net.IPv4(8, 8, 8, 8)
		if dnsMode.Load() == 2 {
			address = net.IPv4(127, 0, 0, 1)
		}
		answer.Answer = []dns.RR{&dns.A{Hdr: dns.RR_Header{Name: question.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60}, A: address}}
		wire, _ := answer.Pack()
		w.Header().Set("Content-Type", "application/dns-message")
		_, _ = w.Write(wire)
	}))
	defer doh.Close()
	roots := x509.NewCertPool()
	roots.AddCert(origin.Certificate())
	roots.AddCert(doh.Certificate())
	probes := make(chan string, 8)
	host, port := testSOCKS(t, origin.Listener.Addr().String(), probes, false)
	dohPort := doh.Listener.Addr().(*net.TCPAddr).Port
	originPort := origin.Listener.Addr().(*net.TCPAddr).Port
	prober := &SOCKSProbe{RootCAs: roots, Direct: netpolicy.Dialer{ResolveIPs: func(context.Context, string) ([]netip.Addr, error) {
		return []netip.Addr{netip.MustParseAddr("9.9.9.9")}, nil
	}, Connect: func(ctx context.Context, network, address string) (net.Conn, error) {
		if address != net.JoinHostPort("9.9.9.9", strconv.Itoa(dohPort)) {
			t.Errorf("DoH address not pinned: %s", address)
		}
		return (&net.Dialer{}).DialContext(ctx, network, doh.Listener.Addr().String())
	}}}
	request := backend.NodeProbe{Host: host, Port: port, URL: "https://example.com:" + strconv.Itoa(originPort) + "/check", Resolver: "https://example.com:" + strconv.Itoa(dohPort) + "/dns-query"}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	passed, err := prober.Probe(ctx, request)
	if err != nil || !passed {
		t.Fatal("TLS/HTTP status compatibility", passed, err)
	}
	if target := <-probes; target != net.JoinHostPort("8.8.8.8", strconv.Itoa(originPort)) {
		t.Fatal("DoH target", target)
	}
	firstDNSCount := dnsRequests.Load()
	if firstDNSCount < 1 {
		t.Fatal("DoH was not queried")
	}
	_, _ = prober.Probe(ctx, request)
	<-probes
	if dnsRequests.Load() != firstDNSCount {
		t.Fatalf("DoH cache not shared between checks: before=%d after=%d", firstDNSCount, dnsRequests.Load())
	}
	dnsMode.Store(1)
	prober.ClearDNSCache()
	passed, err = prober.Probe(ctx, request)
	if err != nil || !passed {
		t.Fatal("DoH failure must permit SOCKS domain fallback", passed, err)
	}
	if target := <-probes; target != net.JoinHostPort("example.com", strconv.Itoa(originPort)) {
		t.Fatal("fallback target", target)
	}
	dnsMode.Store(2)
	prober.ClearDNSCache()
	passed, err = prober.Probe(ctx, request)
	if err == nil || passed {
		t.Fatal("private DoH answer used", passed, err)
	}
	if len(probes) != 0 || originRequests.Load() != 3 {
		t.Fatal("private answer reached SOCKS")
	}
	request.URL = "https://127.0.0.1/check"
	if passed, err = prober.Probe(ctx, request); err == nil || passed {
		t.Fatal("private URL accepted")
	}
}

func TestStrategyProbeAcceptsVerifiedHTTPSAnyStatusAndRejectsHTTPBlockPages(t *testing.T) {
	var status atomic.Int32
	status.Store(403)
	methods := make(chan string, 8)
	tlsOrigin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		methods <- r.Method
		w.WriteHeader(int(status.Load()))
	}))
	defer tlsOrigin.Close()
	httpOrigin := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		methods <- r.Method
		w.WriteHeader(int(status.Load()))
	}))
	defer httpOrigin.Close()
	roots := x509.NewCertPool()
	roots.AddCert(tlsOrigin.Certificate())
	tlsHost, tlsPort := testSOCKS(t, tlsOrigin.Listener.Addr().String(), make(chan string, 8), false)
	httpHost, httpPort := testSOCKS(t, httpOrigin.Listener.Addr().String(), make(chan string, 8), false)
	probe := SOCKSProbe{RootCAs: roots}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// Connectivity check (RequireSuccess=false) keeps HEAD + any status.
	tlsReq := backend.NodeProbe{Host: tlsHost, Port: tlsPort, URL: "https://example.com:" + strconv.Itoa(tlsOrigin.Listener.Addr().(*net.TCPAddr).Port) + "/check", Resolver: "system"}
	if ok, err := probe.Probe(ctx, tlsReq); err != nil || !ok {
		t.Fatal("ordinary connectivity changed", ok, err)
	}
	if method := <-methods; method != http.MethodHead {
		t.Fatal(method)
	}

	// Strategy probe over verified HTTPS accepts 403/404/302/204 (bare CDN/API domains).
	tlsReq.RequireSuccess = true
	for _, code := range []int32{403, 404, http.StatusFound, 204} {
		status.Store(code)
		if ok, err := probe.Probe(ctx, tlsReq); err != nil || !ok {
			t.Fatalf("verified HTTPS status %d rejected: ok=%v err=%v", code, ok, err)
		}
		if method := <-methods; method != http.MethodGet {
			t.Fatal(method)
		}
	}

	// Plain HTTP strategy probes still reject ISP-injectable 403/302 and accept 204.
	httpReq := backend.NodeProbe{Host: httpHost, Port: httpPort, URL: "http://example.com:" + strconv.Itoa(httpOrigin.Listener.Addr().(*net.TCPAddr).Port) + "/check", Resolver: "system", RequireSuccess: true}
	for _, code := range []int32{403, http.StatusFound} {
		status.Store(code)
		if ok, err := probe.Probe(ctx, httpReq); err != nil || ok {
			t.Fatalf("plain HTTP block status %d verified a strategy: ok=%v err=%v", code, ok, err)
		}
		<-methods
	}
	status.Store(204)
	if ok, err := probe.Probe(ctx, httpReq); err != nil || !ok {
		t.Fatalf("plain HTTP 204 rejected: ok=%v err=%v", ok, err)
	}
	<-methods
}

func TestStrategyProbeDetectsTruncatedBodyBlock(t *testing.T) {
	origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Advertise 32 KiB body but close the connection after 16 KiB (simulating TSPU 16KB block).
		w.Header().Set("Content-Length", "32768")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(make([]byte, 16384))
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		if hijacker, ok := w.(http.Hijacker); ok {
			conn, _, err := hijacker.Hijack()
			if err == nil {
				_ = conn.Close()
			}
		}
	}))
	defer origin.Close()
	roots := x509.NewCertPool()
	roots.AddCert(origin.Certificate())
	host, port := testSOCKS(t, origin.Listener.Addr().String(), make(chan string, 1), false)
	probe := SOCKSProbe{RootCAs: roots}
	req := backend.NodeProbe{
		Host: host, Port: port,
		URL:            "https://example.com:" + strconv.Itoa(origin.Listener.Addr().(*net.TCPAddr).Port) + "/video",
		Resolver:       "system",
		RequireSuccess: true,
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if ok, err := probe.Probe(ctx, req); ok || err == nil {
		t.Fatalf("truncated 16KB body was accepted: ok=%v err=%v", ok, err)
	}
}

func TestSOCKSProbeDoHFailoverIPv6AndPreResolve(t *testing.T) {
	origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusNotFound)
	}))
	defer origin.Close()

	var deadCalls atomic.Int32
	deadDoH := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		deadCalls.Add(1)
		w.WriteHeader(http.StatusServiceUnavailable)
	}))
	defer deadDoH.Close()

	var liveCalls atomic.Int32
	liveDoH := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		liveCalls.Add(1)
		body, _ := io.ReadAll(r.Body)
		q := new(dns.Msg)
		_ = q.Unpack(body)
		ans := new(dns.Msg)
		ans.SetReply(q)
		// Return IPv6-only (AAAA) for ipv6only.example.com, and IPv4 for other hosts.
		if q.Question[0].Qtype == dns.TypeAAAA && strings.HasPrefix(q.Question[0].Name, "ipv6only.example.com.") {
			ans.Answer = []dns.RR{&dns.AAAA{
				Hdr:  dns.RR_Header{Name: q.Question[0].Name, Rrtype: dns.TypeAAAA, Class: dns.ClassINET, Ttl: 60},
				AAAA: net.ParseIP("2606:4700:4700::1111"),
			}}
		} else if q.Question[0].Qtype == dns.TypeA && !strings.HasPrefix(q.Question[0].Name, "ipv6only.example.com.") {
			ans.Answer = []dns.RR{&dns.A{
				Hdr: dns.RR_Header{Name: q.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60},
				A:   net.IPv4(9, 9, 9, 9),
			}}
		}
		wire, _ := ans.Pack()
		w.Header().Set("Content-Type", "application/dns-message")
		_, _ = w.Write(wire)
	}))
	defer liveDoH.Close()

	roots := x509.NewCertPool()
	roots.AddCert(origin.Certificate())
	roots.AddCert(deadDoH.Certificate())
	roots.AddCert(liveDoH.Certificate())

	deadPort := deadDoH.Listener.Addr().(*net.TCPAddr).Port
	livePort := liveDoH.Listener.Addr().(*net.TCPAddr).Port
	originPort := origin.Listener.Addr().(*net.TCPAddr).Port
	deadURL := "https://example.com:" + strconv.Itoa(deadPort) + "/dns-query"
	liveURL := "https://example.com:" + strconv.Itoa(livePort) + "/dns-query"

	prober := &SOCKSProbe{
		RootCAs: roots,
		Direct: netpolicy.Dialer{
			ResolveIPs: func(context.Context, string) ([]netip.Addr, error) {
				return []netip.Addr{netip.MustParseAddr("1.1.1.1")}, nil
			},
			Connect: func(ctx context.Context, network, address string) (net.Conn, error) {
				_, p, _ := net.SplitHostPort(address)
				switch p {
				case strconv.Itoa(deadPort):
					return (&net.Dialer{}).DialContext(ctx, network, deadDoH.Listener.Addr().String())
				case strconv.Itoa(livePort):
					return (&net.Dialer{}).DialContext(ctx, network, liveDoH.Listener.Addr().String())
				default:
					return (&net.Dialer{}).DialContext(ctx, network, origin.Listener.Addr().String())
				}
			},
		},
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// PreResolve marks deadDoH failed on the first host and skips it for the second host.
	url1 := "https://ipv6only.example.com:" + strconv.Itoa(originPort) + "/"
	url2 := "https://second.example.com:" + strconv.Itoa(originPort) + "/"
	prober.PreResolve(ctx, []string{url1, url2}, []string{deadURL, liveURL})
	deadAfterFirstBatch := deadCalls.Load()
	if deadAfterFirstBatch == 0 || liveCalls.Load() == 0 {
		t.Fatalf("expected failover from dead to live DoH: dead=%d live=%d", deadAfterFirstBatch, liveCalls.Load())
	}

	probes := make(chan string, 4)
	host, port := testSOCKS(t, origin.Listener.Addr().String(), probes, false)
	liveBeforeProbe := liveCalls.Load()

	// Probe for IPv6-only host hits cache (0 extra DoH calls) and dials IPv6 literal via SOCKS.
	ok, err := prober.Probe(ctx, backend.NodeProbe{
		Host: host, Port: port, URL: url1, Resolvers: []string{deadURL, liveURL}, RequireSuccess: true,
	})
	if err != nil || !ok {
		t.Fatalf("IPv6-only probe failed: ok=%v err=%v", ok, err)
	}
	if got := <-probes; got != net.JoinHostPort("2606:4700:4700::1111", strconv.Itoa(originPort)) {
		t.Fatalf("expected IPv6 target, got %q", got)
	}
	if liveCalls.Load() != liveBeforeProbe || deadCalls.Load() != deadAfterFirstBatch {
		t.Fatalf("PreResolve cache was not reused: dead=%d->%d live=%d->%d", deadAfterFirstBatch, deadCalls.Load(), liveBeforeProbe, liveCalls.Load())
	}

	// ProbeDirect works directly without SOCKS5.
	ok, err = prober.ProbeDirect(ctx, backend.NodeProbe{
		URL: "https://example.com:" + strconv.Itoa(originPort) + "/", Resolvers: []string{deadURL, liveURL}, RequireSuccess: true,
	})
	if err != nil || !ok {
		t.Fatalf("ProbeDirect failed: ok=%v err=%v", ok, err)
	}
	if deadCalls.Load() != deadAfterFirstBatch {
		t.Fatalf("dead DoH was re-queried despite failure TTL: before=%d after=%d", deadAfterFirstBatch, deadCalls.Load())
	}
}

func TestSOCKSProbeMultiIPDialFailover(t *testing.T) {
	origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer origin.Close()

	doh := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		q := new(dns.Msg)
		_ = q.Unpack(body)
		ans := new(dns.Msg)
		ans.SetReply(q)
		if q.Question[0].Qtype == dns.TypeA {
			ans.Answer = []dns.RR{
				&dns.A{Hdr: dns.RR_Header{Name: q.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60}, A: net.IPv4(1, 0, 0, 1)},
				&dns.A{Hdr: dns.RR_Header{Name: q.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60}, A: net.IPv4(8, 8, 4, 4)},
			}
		}
		wire, _ := ans.Pack()
		w.Header().Set("Content-Type", "application/dns-message")
		_, _ = w.Write(wire)
	}))
	defer doh.Close()

	roots := x509.NewCertPool()
	roots.AddCert(origin.Certificate())
	roots.AddCert(doh.Certificate())

	dohPort := doh.Listener.Addr().(*net.TCPAddr).Port
	originPort := origin.Listener.Addr().(*net.TCPAddr).Port
	var dialed []string
	prober := &SOCKSProbe{
		RootCAs: roots,
		Direct: netpolicy.Dialer{
			ResolveIPs: func(context.Context, string) ([]netip.Addr, error) {
				return []netip.Addr{netip.MustParseAddr("9.9.9.9")}, nil
			},
			Connect: func(ctx context.Context, network, address string) (net.Conn, error) {
				host, port, _ := net.SplitHostPort(address)
				if port == strconv.Itoa(dohPort) {
					return (&net.Dialer{}).DialContext(ctx, network, doh.Listener.Addr().String())
				}
				dialed = append(dialed, host)
				if host == "1.0.0.1" {
					return nil, net.ErrClosed
				}
				return (&net.Dialer{}).DialContext(ctx, network, origin.Listener.Addr().String())
			},
		},
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	ok, err := prober.ProbeDirect(ctx, backend.NodeProbe{
		URL:            "https://example.com:" + strconv.Itoa(originPort) + "/",
		Resolvers:      []string{"https://example.com:" + strconv.Itoa(dohPort) + "/dns-query"},
		RequireSuccess: true,
	})
	if err != nil || !ok {
		t.Fatalf("multi-IP failover failed: ok=%v err=%v", ok, err)
	}
	if len(dialed) != 2 || dialed[0] != "1.0.0.1" || dialed[1] != "8.8.4.4" {
		t.Fatalf("expected failover 1.0.0.1 -> 8.8.4.4, got %v", dialed)
	}
}

func TestStrategyProbeAcceptsRealWorldResponseHeaders(t *testing.T) {
	origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Security-Policy", strings.Repeat("a", 12000))
		w.WriteHeader(http.StatusNoContent)
	}))
	defer origin.Close()
	roots := x509.NewCertPool()
	roots.AddCert(origin.Certificate())
	host, port := testSOCKS(t, origin.Listener.Addr().String(), make(chan string, 1), false)
	probe := SOCKSProbe{RootCAs: roots}
	request := backend.NodeProbe{
		Host: host, Port: port,
		URL:            "https://example.com:" + strconv.Itoa(origin.Listener.Addr().(*net.TCPAddr).Port) + "/check",
		Resolver:       "system",
		RequireSuccess: true,
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if ok, err := probe.Probe(ctx, request); err != nil || !ok {
		t.Fatalf("realistic response headers rejected: ok=%v err=%v", ok, err)
	}
}

func TestSOCKSProbeMultiIPFailoverWhenFirstIPTimesOut(t *testing.T) {
	origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer origin.Close()

	doh := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		q := new(dns.Msg)
		_ = q.Unpack(body)
		ans := new(dns.Msg)
		ans.SetReply(q)
		if q.Question[0].Qtype == dns.TypeA {
			ans.Answer = []dns.RR{
				&dns.A{Hdr: dns.RR_Header{Name: q.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60}, A: net.IPv4(1, 0, 0, 1)},
				&dns.A{Hdr: dns.RR_Header{Name: q.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60}, A: net.IPv4(8, 8, 4, 4)},
			}
		}
		wire, _ := ans.Pack()
		w.Header().Set("Content-Type", "application/dns-message")
		_, _ = w.Write(wire)
	}))
	defer doh.Close()

	roots := x509.NewCertPool()
	roots.AddCert(origin.Certificate())
	roots.AddCert(doh.Certificate())

	dohPort := doh.Listener.Addr().(*net.TCPAddr).Port
	originPort := origin.Listener.Addr().(*net.TCPAddr).Port
	var dialed []string
	prober := &SOCKSProbe{
		RootCAs: roots,
		Direct: netpolicy.Dialer{
			ResolveIPs: func(context.Context, string) ([]netip.Addr, error) {
				return []netip.Addr{netip.MustParseAddr("9.9.9.9")}, nil
			},
			Connect: func(ctx context.Context, network, address string) (net.Conn, error) {
				host, port, _ := net.SplitHostPort(address)
				if port == strconv.Itoa(dohPort) {
					return (&net.Dialer{}).DialContext(ctx, network, doh.Listener.Addr().String())
				}
				dialed = append(dialed, host)
				if host == "1.0.0.1" {
					// Simulate a blackholed IP that never responds until its slice expires.
					<-ctx.Done()
					return nil, ctx.Err()
				}
				return (&net.Dialer{}).DialContext(ctx, network, origin.Listener.Addr().String())
			},
		},
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	ok, err := prober.ProbeDirect(ctx, backend.NodeProbe{
		URL:            "https://example.com:" + strconv.Itoa(originPort) + "/",
		Resolvers:      []string{"https://example.com:" + strconv.Itoa(dohPort) + "/dns-query"},
		RequireSuccess: true,
	})
	if err != nil || !ok {
		t.Fatalf("multi-IP timeout failover failed: ok=%v err=%v dialed=%v", ok, err, dialed)
	}
	if len(dialed) != 2 || dialed[0] != "1.0.0.1" || dialed[1] != "8.8.4.4" {
		t.Fatalf("expected timeout failover 1.0.0.1 -> 8.8.4.4, got %v", dialed)
	}
}

func TestSOCKSProbeNXDOMAINDoesNotBanResolverAndPoisonedFailsOver(t *testing.T) {
	var primaryCalls atomic.Int32
	primaryDoH := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		primaryCalls.Add(1)
		body, _ := io.ReadAll(r.Body)
		q := new(dns.Msg)
		_ = q.Unpack(body)
		ans := new(dns.Msg)
		ans.SetReply(q)
		name := q.Question[0].Name
		switch {
		case strings.HasPrefix(name, "missing.example.com."):
			ans.Rcode = dns.RcodeNameError
		case strings.HasPrefix(name, "filtered.example.com."):
			if q.Question[0].Qtype == dns.TypeA {
				ans.Answer = []dns.RR{&dns.A{
					Hdr: dns.RR_Header{Name: name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60},
					A:   net.IPv4(0, 0, 0, 0),
				}}
			}
		default:
			if q.Question[0].Qtype == dns.TypeA {
				ans.Answer = []dns.RR{&dns.A{
					Hdr: dns.RR_Header{Name: name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60},
					A:   net.IPv4(8, 8, 8, 8),
				}}
			}
		}
		wire, _ := ans.Pack()
		w.Header().Set("Content-Type", "application/dns-message")
		_, _ = w.Write(wire)
	}))
	defer primaryDoH.Close()

	var backupCalls atomic.Int32
	backupDoH := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		backupCalls.Add(1)
		body, _ := io.ReadAll(r.Body)
		q := new(dns.Msg)
		_ = q.Unpack(body)
		ans := new(dns.Msg)
		ans.SetReply(q)
		if q.Question[0].Qtype == dns.TypeA {
			ans.Answer = []dns.RR{&dns.A{
				Hdr: dns.RR_Header{Name: q.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60},
				A:   net.IPv4(9, 9, 9, 9),
			}}
		}
		wire, _ := ans.Pack()
		w.Header().Set("Content-Type", "application/dns-message")
		_, _ = w.Write(wire)
	}))
	defer backupDoH.Close()

	roots := x509.NewCertPool()
	roots.AddCert(primaryDoH.Certificate())
	roots.AddCert(backupDoH.Certificate())

	primaryPort := primaryDoH.Listener.Addr().(*net.TCPAddr).Port
	backupPort := backupDoH.Listener.Addr().(*net.TCPAddr).Port
	primaryURL := "https://example.com:" + strconv.Itoa(primaryPort) + "/dns-query"
	backupURL := "https://example.com:" + strconv.Itoa(backupPort) + "/dns-query"

	prober := &SOCKSProbe{
		RootCAs: roots,
		Direct: netpolicy.Dialer{
			ResolveIPs: func(context.Context, string) ([]netip.Addr, error) {
				return []netip.Addr{netip.MustParseAddr("1.1.1.1")}, nil
			},
			Connect: func(ctx context.Context, network, address string) (net.Conn, error) {
				_, p, _ := net.SplitHostPort(address)
				if p == strconv.Itoa(primaryPort) {
					return (&net.Dialer{}).DialContext(ctx, network, primaryDoH.Listener.Addr().String())
				}
				return (&net.Dialer{}).DialContext(ctx, network, backupDoH.Listener.Addr().String())
			},
		},
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	chain := []string{primaryURL, backupURL}

	// 1. NXDOMAIN on missing.example.com must NOT ban primaryDoH for subsequent domains.
	addrs, poisoned := prober.resolveChain(ctx, chain, "missing.example.com")
	if poisoned || len(addrs) != 0 {
		t.Fatalf("expected empty non-poisoned NXDOMAIN result, got addrs=%v poisoned=%v", addrs, poisoned)
	}
	if backupCalls.Load() != 0 {
		t.Fatalf("NXDOMAIN should not have fallen through to backup DoH: backupCalls=%d", backupCalls.Load())
	}
	addrs, poisoned = prober.resolveChain(ctx, chain, "live.example.com")
	if poisoned || len(addrs) != 1 || addrs[0] != netip.MustParseAddr("8.8.8.8") {
		t.Fatalf("primary DoH was wrongly banned after NXDOMAIN: addrs=%v poisoned=%v", addrs, poisoned)
	}
	if backupCalls.Load() != 0 {
		t.Fatalf("expected primary DoH to handle live.example.com without backup: backupCalls=%d", backupCalls.Load())
	}

	// 2. Poisoned 0.0.0.0 from primary DoH must fall through to backup DoH instead of returning poisoned.
	addrs, poisoned = prober.resolveChain(ctx, chain, "filtered.example.com")
	if poisoned || len(addrs) != 1 || addrs[0] != netip.MustParseAddr("9.9.9.9") {
		t.Fatalf("expected failover from poisoned primary to backup 9.9.9.9, got addrs=%v poisoned=%v", addrs, poisoned)
	}
	if backupCalls.Load() == 0 {
		t.Fatal("backup DoH was not queried after poisoned response from primary")
	}

	// 3. When the only resolver returns 0.0.0.0, poisoned is still enforced.
	addrs, poisoned = prober.resolveChain(ctx, []string{primaryURL}, "filtered.example.com")
	if !poisoned || len(addrs) != 0 {
		t.Fatalf("expected poisoned=true when all resolvers return private IPs, got addrs=%v poisoned=%v", addrs, poisoned)
	}

	// 4. Poisoned primary followed by NXDOMAIN or empty NOERROR secondary must continue
	// to a third resolver, and return poisoned if no resolver supplies a public IP.
	var secondaryMode atomic.Int32 // 0 = NXDOMAIN, 1 = empty NOERROR
	secondaryDoH := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		q := new(dns.Msg)
		_ = q.Unpack(body)
		ans := new(dns.Msg)
		ans.SetReply(q)
		if secondaryMode.Load() == 0 {
			ans.Rcode = dns.RcodeNameError
		}
		wire, _ := ans.Pack()
		w.Header().Set("Content-Type", "application/dns-message")
		_, _ = w.Write(wire)
	}))
	defer secondaryDoH.Close()
	roots.AddCert(secondaryDoH.Certificate())
	secondaryPort := secondaryDoH.Listener.Addr().(*net.TCPAddr).Port
	secondaryURL := "https://example.com:" + strconv.Itoa(secondaryPort) + "/dns-query"

	prober3 := &SOCKSProbe{
		RootCAs: roots,
		Direct: netpolicy.Dialer{
			ResolveIPs: func(context.Context, string) ([]netip.Addr, error) {
				return []netip.Addr{netip.MustParseAddr("1.1.1.1")}, nil
			},
			Connect: func(ctx context.Context, network, address string) (net.Conn, error) {
				_, p, _ := net.SplitHostPort(address)
				switch p {
				case strconv.Itoa(primaryPort):
					return (&net.Dialer{}).DialContext(ctx, network, primaryDoH.Listener.Addr().String())
				case strconv.Itoa(secondaryPort):
					return (&net.Dialer{}).DialContext(ctx, network, secondaryDoH.Listener.Addr().String())
				default:
					return (&net.Dialer{}).DialContext(ctx, network, backupDoH.Listener.Addr().String())
				}
			},
		},
	}

	// 0.0.0.0 -> NXDOMAIN -> backup 9.9.9.9
	addrs, poisoned = prober3.resolveChain(ctx, []string{primaryURL, secondaryURL, backupURL}, "filtered.example.com")
	if poisoned || len(addrs) != 1 || addrs[0] != netip.MustParseAddr("9.9.9.9") {
		t.Fatalf("poisoned -> NXDOMAIN -> backup failed: addrs=%v poisoned=%v", addrs, poisoned)
	}
	// 0.0.0.0 -> NXDOMAIN (no 3rd resolver) -> poisoned=true
	prober3.ClearDNSCache()
	addrs, poisoned = prober3.resolveChain(ctx, []string{primaryURL, secondaryURL}, "filtered.example.com")
	if !poisoned || len(addrs) != 0 {
		t.Fatalf("poisoned -> NXDOMAIN without public backup must remain poisoned: addrs=%v poisoned=%v", addrs, poisoned)
	}
	// 0.0.0.0 -> empty NOERROR -> backup 9.9.9.9
	secondaryMode.Store(1)
	prober3.ClearDNSCache()
	addrs, poisoned = prober3.resolveChain(ctx, []string{primaryURL, secondaryURL, backupURL}, "filtered.example.com")
	if poisoned || len(addrs) != 1 || addrs[0] != netip.MustParseAddr("9.9.9.9") {
		t.Fatalf("poisoned -> empty NOERROR -> backup failed: addrs=%v poisoned=%v", addrs, poisoned)
	}
	// 0.0.0.0 -> empty NOERROR (no 3rd resolver) -> poisoned=true
	prober3.ClearDNSCache()
	addrs, poisoned = prober3.resolveChain(ctx, []string{primaryURL, secondaryURL}, "filtered.example.com")
	if !poisoned || len(addrs) != 0 {
		t.Fatalf("poisoned -> empty NOERROR without public backup must remain poisoned: addrs=%v poisoned=%v", addrs, poisoned)
	}
}
