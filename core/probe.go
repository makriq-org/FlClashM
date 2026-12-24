package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"sync"
	"time"
)

const (
	probeConcurrency    = 8
	defaultProbeTimeout = 10 * time.Second
	probeErrorTimeout   = "timeout"
	probeErrorFailed    = "failed"

	probeScanChunk   = 32 * 1024
	probeScanOverlap = 256
)

var probeSlots = make(slots, probeConcurrency)

type probeRoute struct {
	chains      []string
	rule        string
	rulePayload string
}

// engineDialProxy may be implemented by test proxies in unit tests to control
// dialing and reported chains without a live Concord instance.
type engineDialProxy interface {
	engineProxy
	DialProbe(ctx context.Context, address string) (net.Conn, []string, error)
}

type probeDialer struct {
	proxyName string
	testProxy engineDialProxy

	mu    sync.Mutex
	route *probeRoute
}

func (d *probeDialer) dial(ctx context.Context, _ string, address string) (net.Conn, error) {
	if d.testProxy != nil {
		conn, chains, err := d.testProxy.DialProbe(ctx, address)
		if err != nil {
			return nil, err
		}
		d.setRoute(&probeRoute{chains: chains})
		return conn, nil
	}
	if d.proxyName == "DIRECT" {
		conn, err := (&net.Dialer{}).DialContext(ctx, "tcp", address)
		if err != nil {
			return nil, err
		}
		d.setRoute(&probeRoute{chains: []string{"DIRECT"}})
		return conn, nil
	}
	if d.proxyName != "" {
		return nil, fmt.Errorf("pinned probe through proxy %q is not supported by concord", d.proxyName)
	}
	conn, err := engine.DialTunnelTCP(ctx, address)
	if err != nil {
		return nil, err
	}
	if tcpAddr, ok := conn.LocalAddr().(*net.TCPAddr); ok && engine.Connected() {
		if route := engine.LookupConnectionRoute(ctx, uint16(tcpAddr.Port)); route != nil {
			d.setRoute(route)
		}
	}
	return conn, nil
}

func (d *probeDialer) setRoute(route *probeRoute) {
	d.mu.Lock()
	d.route = route
	d.mu.Unlock()
}

func (d *probeDialer) lastRoute() *probeRoute {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.route
}

func probeErrorKind(err error) string {
	var netErr net.Error
	if errors.Is(err, context.DeadlineExceeded) || (errors.As(err, &netErr) && netErr.Timeout()) {
		return probeErrorTimeout
	}
	return probeErrorFailed
}

type probeRequest struct {
	method    string
	url       string
	proxyName string
	headers   map[string]string
	body      []byte
	timeout   time.Duration
	maxBody   int64

	// A followed redirect loses the Location that Netflix names its region in.
	noRedirect bool

	// Russian state and bank sites chain to a root the system stores lack;
	// a check that only asks whether they answer trusts their certificate.
	insecure bool

	// until sees the latest chunk and probeScanOverlap bytes before it.
	until func(tail string) bool
}

func handleProbe(params *ProbeParams) *ProbeResult {
	return runProbe(context.Background(), probeRequest{
		method:    http.MethodGet,
		url:       params.Url,
		proxyName: params.ProxyName,
		headers:   params.Headers,
		timeout:   timeoutFromMillis(params.Timeout, defaultProbeTimeout),
		maxBody:   params.MaxBody,
	})
}

// runProbe returns nil when the request never got a slot before its deadline.
func runProbe(parent context.Context, req probeRequest) *ProbeResult {
	result := &ProbeResult{Url: req.url, Chains: []string{}}
	result.CoreEpoch, result.PicksVersion = routeStamp()
	fail := func(err error) *ProbeResult {
		result.Error = probeErrorKind(err)
		result.Message = err.Error()
		return result
	}

	dialer := &probeDialer{proxyName: req.proxyName}
	if req.proxyName != "" {
		if tp := lookupTestProxy(req.proxyName); tp != nil {
			if dp, ok := tp.(engineDialProxy); ok {
				dialer.testProxy = dp
			}
		} else if req.proxyName != "DIRECT" {
			if !engine.Connected() {
				return fail(fmt.Errorf("proxy %q is not part of the applied config", req.proxyName))
			}
			proxies := proxiesWithDescriptions()
			if _, ok := proxies[req.proxyName]; !ok {
				return fail(fmt.Errorf("proxy %q is not part of the applied config", req.proxyName))
			}
		}
	}

	tlsConfig := &tls.Config{
		MinVersion:         tls.VersionTLS12,
		InsecureSkipVerify: req.insecure,
	}

	timeout := req.timeout
	if timeout <= 0 {
		timeout = defaultProbeTimeout
	}
	if !probeSlots.acquireWithin(parent, timeout) {
		return nil
	}
	defer probeSlots.release()

	ctx, cancel := context.WithTimeout(parent, timeout)
	defer cancel()

	var body io.Reader
	if len(req.body) > 0 {
		body = bytes.NewReader(req.body)
	}
	method := req.method
	if method == "" {
		method = http.MethodGet
	}
	request, err := http.NewRequestWithContext(ctx, method, req.url, body)
	if err != nil {
		return fail(err)
	}
	for name, value := range req.headers {
		request.Header.Set(name, value)
	}
	transport := &http.Transport{
		DialContext:         dialer.dial,
		TLSClientConfig:     tlsConfig,
		TLSHandshakeTimeout: timeout,
		MaxIdleConns:        1,
		IdleConnTimeout:     timeout,
	}
	defer transport.CloseIdleConnections()
	client := &http.Client{Transport: transport}
	if req.noRedirect {
		client.CheckRedirect = func(*http.Request, []*http.Request) error {
			return http.ErrUseLastResponse
		}
	}

	start := time.Now()
	response, err := client.Do(request)
	if err != nil {
		return fail(err)
	}
	defer func() {
		_ = response.Body.Close()
	}()
	result.Delay = time.Since(start).Milliseconds()
	result.StatusCode = response.StatusCode
	result.header = response.Header
	result.Url = response.Request.URL.String()
	if route := dialer.lastRoute(); route != nil {
		result.Chains = route.chains
		result.Rule = route.rule
		result.RulePayload = route.rulePayload
	}
	if req.maxBody > 0 {
		result.Body = readProbeBody(response.Body, req.maxBody, req.until)
	}
	return result
}

func readProbeBody(body io.Reader, maxBody int64, until func(string) bool) string {
	limited := io.LimitReader(body, maxBody)
	if until == nil {
		payload, _ := io.ReadAll(limited)
		return string(payload)
	}
	var buffer bytes.Buffer
	chunk := make([]byte, probeScanChunk)
	for {
		n, err := limited.Read(chunk)
		if n > 0 {
			start := max(0, buffer.Len()-probeScanOverlap)
			buffer.Write(chunk[:n])
			if until(string(buffer.Bytes()[start:])) {
				break
			}
		}
		if err != nil {
			break
		}
	}
	return buffer.String()
}
