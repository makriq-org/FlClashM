package transport

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"io"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"time"

	"core/backend"
	"core/backend/compile"
	"core/backend/netpolicy"
	"github.com/miekg/dns"
	"golang.org/x/net/proxy"
	"golang.org/x/sync/singleflight"
)

// Probes must tolerate ordinary real-world response headers: a YouTube page
// emits more than 8 KiB of security and reporting headers. The bound stays
// small enough to keep a single probe cheap.
const (
	probeResponseHeaderLimit = 64 << 10
	// Reading up to 64 KiB catches DPI rules that allow TLS handshakes and
	// HTTP headers through but reset or throttle streams around 16 KiB.
	probeResponseBodyLimit = 64 << 10
	probeDNSCacheLimit     = 512
	probeDNSCacheTTL       = 5 * time.Minute
	probeDNSNegativeTTL    = 30 * time.Second
	probeResolverFailTTL   = 5 * time.Minute
	probeMaxDialTargets    = 3
)

var errDNSNotFound = errors.New("DNS name does not exist")

type dnsEntry struct {
	addresses []netip.Addr
	poisoned  bool
	expires   time.Time
}

// SOCKSProbe performs bounded HTTP(S) probes with origin certificate checking,
// resilient DoH failover (IPv4+IPv6), and multi-IP dialing.
// Counts, thresholds, retry budgets and decisions belong to RuntimeCoordinator.
type SOCKSProbe struct {
	epoch             uint64
	Direct            netpolicy.Dialer
	RootCAs           *x509.CertPool
	mu                sync.Mutex
	cache             map[string]dnsEntry
	preferredResolver string
	failedResolvers   map[string]time.Time
	flights           singleflight.Group
}

func (p *SOCKSProbe) ClearDNSCache() {
	p.mu.Lock()
	p.cache = nil
	p.preferredResolver = ""
	p.failedResolvers = nil
	p.epoch++
	p.mu.Unlock()
}

func (p *SOCKSProbe) Probe(ctx context.Context, request backend.NodeProbe) (bool, error) {
	return p.probe(ctx, request, nil)
}

// ProbeDirect executes the same bounded HTTP(S) probe directly via p.Direct,
// without routing through a local SOCKS5 listener, to establish a DPI baseline.
func (p *SOCKSProbe) ProbeDirect(ctx context.Context, request backend.NodeProbe) (bool, error) {
	ctx, cancel := context.WithTimeout(ctx, time.Minute)
	defer cancel()
	endpoint, targets, port, err := p.prepareTarget(ctx, request)
	if err != nil {
		return false, err
	}
	dialOne := func(ctx context.Context, network, target string) (net.Conn, error) {
		return p.Direct.DialContext(ctx, network, net.JoinHostPort(target, port))
	}
	return p.executeHTTPProbe(ctx, endpoint, targets, request.RequireSuccess, dialOne)
}

// PreResolve warms the DoH cache for all unique probe hostnames before strategy
// batches begin, so slow or failing DoH resolvers do not consume strategy
// verification timeouts.
func (p *SOCKSProbe) PreResolve(ctx context.Context, urls []string, resolvers []string) {
	chain := effectiveResolvers("", resolvers)
	if isSystemResolverChain(chain) {
		return
	}
	validChain := make([]string, 0, len(chain))
	for _, r := range chain {
		if err := validateDoHResolver(r); err == nil {
			validChain = append(validChain, r)
		}
	}
	if len(validChain) == 0 {
		return
	}
	hosts := make([]string, 0, len(urls))
	seen := map[string]bool{}
	for _, raw := range urls {
		if netpolicy.ValidateURL(raw) != nil {
			continue
		}
		u, err := url.Parse(raw)
		if err != nil {
			continue
		}
		host := strings.ToLower(strings.TrimSuffix(u.Hostname(), "."))
		if host == "" || seen[host] {
			continue
		}
		if _, err := netip.ParseAddr(host); err == nil {
			continue
		}
		seen[host] = true
		hosts = append(hosts, host)
	}
	if len(hosts) == 0 {
		return
	}
	// Resolve the first host synchronously so a dead primary DoH is marked
	// failed once before fanning out across the remaining hosts.
	p.resolveChain(ctx, validChain, hosts[0])
	if len(hosts) == 1 || ctx.Err() != nil {
		return
	}
	jobs := make(chan string, len(hosts)-1)
	for _, host := range hosts[1:] {
		jobs <- host
	}
	close(jobs)
	var workers sync.WaitGroup
	for range min(8, len(hosts)-1) {
		workers.Go(func() {
			for host := range jobs {
				if ctx.Err() != nil {
					return
				}
				p.resolveChain(ctx, validChain, host)
			}
		})
	}
	workers.Wait()
}

func (p *SOCKSProbe) probe(ctx context.Context, request backend.NodeProbe, check func() error) (bool, error) {
	ctx, cancel := context.WithTimeout(ctx, time.Minute)
	defer cancel()
	if request.Host != "127.0.0.1" || request.Port < 1 || request.Port > 65535 {
		return false, errors.New("probe requires a loopback SOCKS listener")
	}
	endpoint, targets, port, err := p.prepareTarget(ctx, request)
	if err != nil {
		return false, err
	}
	socksAddress := net.JoinHostPort(request.Host, strconv.Itoa(request.Port))
	var auth *proxy.Auth
	if request.Username != "" || request.Password != "" {
		if request.Username == "" || request.Password == "" {
			return false, errors.New("SOCKS proxy probe requires both service credentials")
		}
		auth = &proxy.Auth{User: request.Username, Password: request.Password}
	}
	var forward proxy.Dialer = &net.Dialer{}
	if check != nil {
		forward = &processDialer{check: check}
	}
	dialer, err := proxy.SOCKS5("tcp", socksAddress, auth, forward)
	if err != nil {
		return false, err
	}
	contextDialer := dialer.(proxy.ContextDialer)
	dialOne := func(ctx context.Context, network, target string) (net.Conn, error) {
		return contextDialer.DialContext(ctx, network, net.JoinHostPort(target, port))
	}
	return p.executeHTTPProbe(ctx, endpoint, targets, request.RequireSuccess, dialOne)
}

func (p *SOCKSProbe) prepareTarget(ctx context.Context, request backend.NodeProbe) (*url.URL, []string, string, error) {
	if err := netpolicy.ValidateURL(request.URL); err != nil {
		return nil, nil, "", err
	}
	endpoint, err := url.Parse(request.URL)
	if err != nil {
		return nil, nil, "", err
	}
	host := endpoint.Hostname()
	targets := []string{host}
	if ip, e := netip.ParseAddr(host); e == nil {
		if !netpolicy.PublicIP(ip) {
			return nil, nil, "", errors.New("private probe address")
		}
	} else {
		chain := effectiveResolvers(request.Resolver, request.Resolvers)
		if !isSystemResolverChain(chain) {
			for _, r := range chain {
				if err := validateDoHResolver(r); err != nil {
					return nil, nil, "", err
				}
			}
			answers, poisoned := p.resolveChain(ctx, chain, host)
			if ctx.Err() != nil {
				return nil, nil, "", ctx.Err()
			}
			if poisoned {
				return nil, nil, "", errors.New("probe DNS returned only private addresses")
			}
			if len(answers) > 0 {
				targets = selectDialTargets(answers)
			}
			// Unreachable/empty DoH retains the compatible SOCKS/system domain fallback.
		}
	}
	port := endpoint.Port()
	if port == "" {
		port = "443"
		if endpoint.Scheme == "http" {
			port = "80"
		}
	}
	return endpoint, targets, port, nil
}

func (p *SOCKSProbe) executeHTTPProbe(
	ctx context.Context,
	endpoint *url.URL,
	targets []string,
	requireSuccess bool,
	dialOne func(context.Context, string, string) (net.Conn, error),
) (bool, error) {
	transport := &http.Transport{
		DisableKeepAlives:      true,
		DisableCompression:     requireSuccess,
		MaxResponseHeaderBytes: probeResponseHeaderLimit,
		TLSClientConfig:        &tls.Config{RootCAs: p.RootCAs, MinVersion: tls.VersionTLS12},
	}
	defer transport.CloseIdleConnections()
	reqCtx := ctx
	transport.DialContext = func(dialCtx context.Context, network, address string) (net.Conn, error) {
		baseCtx, baseCancel := context.WithCancel(reqCtx)
		defer baseCancel()
		stop := context.AfterFunc(dialCtx, baseCancel)
		defer stop()
		var lastErr error
		for i, target := range targets {
			attemptCtx := baseCtx
			var cancel context.CancelFunc
			if len(targets) > 1 && i < len(targets)-1 {
				if deadline, ok := baseCtx.Deadline(); ok {
					remaining := time.Until(deadline)
					if remaining <= 0 {
						return nil, context.DeadlineExceeded
					}
					slice := remaining / time.Duration(len(targets)-i)
					if slice < 750*time.Millisecond {
						slice = min(remaining, 750*time.Millisecond)
					}
					attemptCtx, cancel = context.WithTimeout(baseCtx, slice)
				}
			}
			conn, err := dialOne(attemptCtx, network, target)
			if cancel != nil {
				cancel()
			}
			if err == nil {
				return conn, nil
			}
			lastErr = err
			if baseCtx.Err() != nil {
				return nil, baseCtx.Err()
			}
		}
		if lastErr == nil {
			lastErr = errors.New("no probe target addresses")
		}
		return nil, lastErr
	}
	client := &http.Client{
		Transport:     transport,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
	method := http.MethodHead
	if requireSuccess {
		method = http.MethodGet
	}
	req, err := http.NewRequestWithContext(ctx, method, endpoint.String(), nil)
	if err != nil {
		return false, err
	}
	req.Header.Set("Connection", "close")
	if requireSuccess {
		req.Header.Set("Accept-Encoding", "identity")
	}
	response, err := client.Do(req)
	if err != nil {
		return false, err
	}
	defer response.Body.Close()
	if requireSuccess {
		if _, err := io.Copy(io.Discard, io.LimitReader(response.Body, probeResponseBodyLimit)); err != nil {
			return false, err
		}
		if endpoint.Scheme == "https" {
			// Verified origin TLS + readable body proves DPI bypass even on
			// bare CDN/API domains that return 3xx/4xx/5xx on "/".
			return response.StatusCode >= 100 && response.StatusCode <= 599, nil
		}
		// Plain HTTP can be hijacked by an ISP block page or redirect.
		return response.StatusCode >= 200 && response.StatusCode < 300, nil
	}
	// A valid HTTP response, including 4xx/5xx, proves connectivity in the
	// established profile contract. Probes do not interpret application status.
	return response.StatusCode >= 100 && response.StatusCode <= 599, nil
}

func effectiveResolvers(resolver string, resolvers []string) []string {
	if len(resolvers) > 0 {
		out := make([]string, 0, len(resolvers))
		seen := map[string]bool{}
		for _, r := range resolvers {
			trimmed := strings.TrimSpace(r)
			if trimmed == "" || seen[trimmed] {
				continue
			}
			seen[trimmed] = true
			out = append(out, trimmed)
		}
		if len(out) > 0 {
			return out
		}
	}
	if trimmed := strings.TrimSpace(resolver); trimmed != "" {
		return []string{trimmed}
	}
	return compile.DefaultByeDPIDoHResolvers
}

func isSystemResolverChain(chain []string) bool {
	return len(chain) == 1 && strings.EqualFold(chain[0], "system")
}

func validateDoHResolver(resolver string) error {
	if err := netpolicy.ValidateURL(resolver); err != nil {
		return err
	}
	u, err := url.Parse(resolver)
	if err != nil || u.Scheme != "https" {
		return errors.New("probe resolver requires HTTPS")
	}
	return nil
}

// selectDialTargets picks up to probeMaxDialTargets public IPs, preferring up
// to two IPv4 addresses plus one IPv6 address when both families exist.
func selectDialTargets(answers []netip.Addr) []string {
	var v4, v6 []string
	for _, ip := range answers {
		if !netpolicy.PublicIP(ip) {
			continue
		}
		if ip.Is4() {
			v4 = append(v4, ip.String())
		} else {
			v6 = append(v6, ip.String())
		}
	}
	out := make([]string, 0, probeMaxDialTargets)
	switch {
	case len(v4) > 0 && len(v6) > 0:
		for i := 0; i < len(v4) && i < 2; i++ {
			out = append(out, v4[i])
		}
		out = append(out, v6[0])
	case len(v4) > 0:
		for i := 0; i < len(v4) && len(out) < probeMaxDialTargets; i++ {
			out = append(out, v4[i])
		}
	default:
		for i := 0; i < len(v6) && len(out) < probeMaxDialTargets; i++ {
			out = append(out, v6[i])
		}
	}
	return out
}

type processDialer struct {
	net.Dialer
	check func() error
}

func (d *processDialer) DialContext(ctx context.Context, network, address string) (net.Conn, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	conn, err := d.Dialer.DialContext(ctx, network, address)
	if err != nil {
		return nil, err
	}
	if err := d.check(); err != nil {
		_ = conn.Close()
		return nil, err
	}
	return &processConn{Conn: conn, check: d.check}, nil
}

type processConn struct {
	net.Conn
	check func() error
}

func (c *processConn) Write(data []byte) (int, error) {
	if err := c.check(); err != nil {
		return 0, err
	}
	return c.Conn.Write(data)
}

type resolveOutcome struct {
	addresses []netip.Addr
	poisoned  bool
}

func (p *SOCKSProbe) resolveChain(ctx context.Context, resolvers []string, host string) ([]netip.Addr, bool) {
	p.mu.Lock()
	epoch := p.epoch
	key := strconv.FormatUint(epoch, 10) + "|" + strings.Join(resolvers, ",") + "|" + host
	entry, ok := p.cache[key]
	p.mu.Unlock()
	if ok && time.Now().Before(entry.expires) {
		return append([]netip.Addr(nil), entry.addresses...), entry.poisoned
	}
	if ctx.Err() != nil {
		return nil, false
	}
	budget := 3 * time.Second
	if deadline, ok := ctx.Deadline(); ok {
		budget = time.Until(deadline) / 2
		if budget < time.Second {
			budget = time.Second
		}
		if budget > 4*time.Second {
			budget = 4 * time.Second
		}
	}
	result := p.flights.DoChan(key, func() (any, error) {
		candidates := p.orderedResolvers(resolvers)
		if len(candidates) == 0 {
			return resolveOutcome{}, nil
		}
		flightCtx, flightCancel := context.WithTimeout(context.WithoutCancel(ctx), budget)
		defer flightCancel()
		chainDeadline := time.Now().Add(budget)
		sawPoisoned := false
		for i, resolver := range candidates {
			if flightCtx.Err() != nil {
				break
			}
			remaining := time.Until(chainDeadline)
			if remaining < 300*time.Millisecond {
				remaining = 300 * time.Millisecond
			}
			perResolver := remaining
			if len(candidates)-i > 1 {
				perResolver = min(remaining, 2500*time.Millisecond)
			}
			queryCtx, cancel := context.WithTimeout(flightCtx, perResolver)
			answers, err := p.queryDNS(queryCtx, resolver, host)
			cancel()
			if err != nil {
				if flightCtx.Err() != nil {
					break
				}
				if errors.Is(err, errDNSNotFound) {
					if sawPoisoned {
						continue
					}
					p.storeCache(epoch, key, dnsEntry{expires: time.Now().Add(probeDNSNegativeTTL)})
					return resolveOutcome{}, nil
				}
				p.markResolverFailed(epoch, resolver)
				continue
			}
			public := make([]netip.Addr, 0, len(answers))
			for _, ip := range answers {
				if netpolicy.PublicIP(ip) {
					public = append(public, ip)
				}
			}
			if len(answers) > 0 && len(public) == 0 {
				sawPoisoned = true
				continue
			}
			if len(public) == 0 && sawPoisoned {
				continue
			}
			p.markResolverHealthy(epoch, resolver)
			ttl := probeDNSCacheTTL
			if len(public) == 0 {
				ttl = probeDNSNegativeTTL
			}
			p.storeCache(epoch, key, dnsEntry{addresses: append([]netip.Addr(nil), public...), expires: time.Now().Add(ttl)})
			return resolveOutcome{addresses: public}, nil
		}
		if sawPoisoned {
			outcome := resolveOutcome{poisoned: true}
			p.storeCache(epoch, key, dnsEntry{poisoned: true, expires: time.Now().Add(10 * time.Second)})
			return outcome, nil
		}
		if flightCtx.Err() != nil {
			return resolveOutcome{}, flightCtx.Err()
		}
		return resolveOutcome{}, nil
	})
	select {
	case <-ctx.Done():
		return nil, false
	case value := <-result:
		if value.Err != nil {
			return nil, false
		}
		outcome := value.Val.(resolveOutcome)
		return outcome.addresses, outcome.poisoned
	}
}

func (p *SOCKSProbe) orderedResolvers(resolvers []string) []string {
	now := time.Now()
	p.mu.Lock()
	preferred := p.preferredResolver
	var active []string
	hasPreferred := false
	for _, r := range resolvers {
		if exp, failed := p.failedResolvers[r]; failed && now.Before(exp) {
			continue
		}
		if r == preferred {
			hasPreferred = true
			continue
		}
		active = append(active, r)
	}
	p.mu.Unlock()
	if hasPreferred {
		return append([]string{preferred}, active...)
	}
	return active
}

func (p *SOCKSProbe) markResolverHealthy(epoch uint64, resolver string) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.epoch != epoch {
		return
	}
	p.preferredResolver = resolver
	delete(p.failedResolvers, resolver)
}

func (p *SOCKSProbe) markResolverFailed(epoch uint64, resolver string) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.epoch != epoch {
		return
	}
	if p.failedResolvers == nil {
		p.failedResolvers = map[string]time.Time{}
	}
	p.failedResolvers[resolver] = time.Now().Add(probeResolverFailTTL)
	if p.preferredResolver == resolver {
		p.preferredResolver = ""
	}
}

func (p *SOCKSProbe) storeCache(epoch uint64, key string, entry dnsEntry) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.epoch != epoch {
		return
	}
	if p.cache == nil || len(p.cache) >= probeDNSCacheLimit {
		p.cache = map[string]dnsEntry{}
	}
	p.cache[key] = entry
}

func (p *SOCKSProbe) queryDNS(ctx context.Context, resolver, host string) ([]netip.Addr, error) {
	type rrResult struct {
		ips []netip.Addr
		err error
	}
	v4Ch := make(chan rrResult, 1)
	v6Ch := make(chan rrResult, 1)
	go func() {
		ips, err := p.queryDNSType(ctx, resolver, host, dns.TypeA)
		v4Ch <- rrResult{ips, err}
	}()
	go func() {
		ips, err := p.queryDNSType(ctx, resolver, host, dns.TypeAAAA)
		v6Ch <- rrResult{ips, err}
	}()
	v4 := <-v4Ch
	v6 := <-v6Ch
	if v4.err != nil && v6.err != nil {
		if errors.Is(v4.err, errDNSNotFound) && errors.Is(v6.err, errDNSNotFound) {
			return nil, errDNSNotFound
		}
		if errors.Is(v4.err, errDNSNotFound) {
			return nil, v6.err
		}
		return nil, v4.err
	}
	seen := map[netip.Addr]bool{}
	merged := make([]netip.Addr, 0, len(v4.ips)+len(v6.ips))
	for _, list := range [][]netip.Addr{v4.ips, v6.ips} {
		for _, ip := range list {
			if !seen[ip] {
				seen[ip] = true
				merged = append(merged, ip)
			}
		}
	}
	return merged, nil
}

func (p *SOCKSProbe) queryDNSType(ctx context.Context, resolver, host string, qtype uint16) ([]netip.Addr, error) {
	query := new(dns.Msg)
	query.SetQuestion(dns.Fqdn(host), qtype)
	body, err := query.Pack()
	if err != nil {
		return nil, err
	}
	transport := &http.Transport{
		DisableKeepAlives:      true,
		MaxResponseHeaderBytes: 8 << 10,
		DialContext:            p.Direct.DialContext,
		TLSClientConfig:        &tls.Config{RootCAs: p.RootCAs, MinVersion: tls.VersionTLS12},
	}
	defer transport.CloseIdleConnections()
	client := &http.Client{
		Transport:     transport,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodPost, resolver, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	request.Header.Set("Accept", "application/dns-message")
	request.Header.Set("Content-Type", "application/dns-message")
	response, err := client.Do(request)
	if err != nil {
		return nil, err
	}
	defer response.Body.Close()
	if response.StatusCode < 200 || response.StatusCode >= 300 {
		return nil, errors.New("DoH HTTP response failed")
	}
	raw, err := io.ReadAll(io.LimitReader(response.Body, (72<<10)+1))
	if err != nil || len(raw) > 72<<10 {
		return nil, errors.New("invalid DoH response length")
	}
	answer := new(dns.Msg)
	if err = answer.Unpack(raw); err != nil || answer.Id != query.Id || !answer.Response {
		return nil, errors.New("invalid DoH response")
	}
	if answer.Rcode == dns.RcodeNameError {
		return nil, errDNSNotFound
	}
	if answer.Rcode != dns.RcodeSuccess {
		return nil, errors.New("invalid DoH response")
	}
	addresses := []netip.Addr{}
	for _, record := range answer.Answer {
		switch v := record.(type) {
		case *dns.A:
			if ip, ok := netip.AddrFromSlice(v.A); ok {
				addresses = append(addresses, ip.Unmap())
			}
		case *dns.AAAA:
			if ip, ok := netip.AddrFromSlice(v.AAAA); ok {
				addresses = append(addresses, ip.Unmap())
			}
		}
	}
	return addresses, nil
}
