package main

import (
	"context"
	"net/http"
	"net/netip"
	"strings"
	"sync"
	"time"
)

const (
	// Racing every source at once would take every probe slot.
	outboundIpConcurrency = 3
	outboundIpStagger     = 800 * time.Millisecond

	outboundIpMaxBody = 4096

	// Kept in step with browserUa in lib/common/constant.dart.
	browserUserAgent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
)

type OutboundIpParams struct {
	ProxyName string   `json:"proxy-name"`
	Urls      []string `json:"urls"`
	Timeout   int64    `json:"timeout"`
}

type OutboundIpResult struct {
	Url          string   `json:"url"`
	Body         string   `json:"body"`
	Delay        int64    `json:"delay"`
	Chains       []string `json:"chains"`
	Error        string   `json:"error,omitempty"`
	CoreEpoch    uint64   `json:"core-epoch"`
	PicksVersion uint64   `json:"picks-version"`
}

// handleOutboundIp takes the first usable answer and cancels the losers so they
// stop occupying probe slots.
func handleOutboundIp(params *OutboundIpParams) *OutboundIpResult {
	epoch, picksVersion := routeStamp()
	failure := func(kind string) *OutboundIpResult {
		return &OutboundIpResult{Error: kind, CoreEpoch: epoch, PicksVersion: picksVersion}
	}
	if len(params.Urls) == 0 {
		return failure(probeErrorFailed)
	}

	timeout := timeoutFromMillis(params.Timeout, defaultProbeTimeout)
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	defer claimOutboundIp(epoch, cancel)()

	// Delegate named-proxy IP lookups directly to Concord when connected and no
	// test proxy override is installed.
	if engine.Connected() && params.ProxyName != "" && lookupTestProxy(params.ProxyName) == nil {
		reply, err := engine.ProbeOutboundIP(ctx, params.ProxyName, params.Urls, uint64(timeout.Milliseconds()))
		if err != nil {
			return failure(probeErrorKind(err))
		}
		if reply != nil {
			chains := reply.Chains
			if chains == nil {
				chains = []string{}
			}
			return &OutboundIpResult{
				Url:          reply.URL,
				Body:         reply.Body,
				Delay:        reply.Delay,
				Chains:       chains,
				Error:        reply.Error,
				CoreEpoch:    epoch,
				PicksVersion: picksVersion,
			}
		}
	}

	answers := make(chan *OutboundIpResult, len(params.Urls))
	next := 0
	inFlight := 0
	start := func() {
		if next >= len(params.Urls) || inFlight >= outboundIpConcurrency {
			return
		}
		url := params.Urls[next]
		next++
		inFlight++
		go func() {
			answers <- probeOutboundIpSource(ctx, url, params.ProxyName, timeout)
		}()
	}

	start()

	stagger := time.NewTicker(outboundIpStagger)
	defer stagger.Stop()
	for inFlight > 0 {
		select {
		case answer := <-answers:
			inFlight--
			if answer != nil {
				return answer
			}
			start()
		case <-stagger.C:
			start()
		case <-ctx.Done():
			return failure(probeErrorKind(ctx.Err()))
		}
	}
	return failure(probeErrorFailed)
}

func probeOutboundIpSource(ctx context.Context, url string, proxyName string, timeout time.Duration) *OutboundIpResult {
	result := runProbe(ctx, probeRequest{
		method:    http.MethodGet,
		url:       url,
		proxyName: proxyName,
		headers:   map[string]string{"User-Agent": browserUserAgent},
		timeout:   timeout,
		maxBody:   outboundIpMaxBody,
	})
	if result == nil || result.Error != "" || result.StatusCode != http.StatusOK || !mentionsIp(result.Body) {
		return nil
	}
	return &OutboundIpResult{
		Url:          url,
		Body:         result.Body,
		Delay:        result.Delay,
		Chains:       result.Chains,
		CoreEpoch:    result.CoreEpoch,
		PicksVersion: result.PicksVersion,
	}
}

// RFC 6598 space for carrier-grade NAT, which IsPrivate leaves out.
var sharedAddressSpace = netip.MustParsePrefix("100.64.0.0/10")

// A rate-limit or captcha page can still answer 200, and Dart cannot fall back
// once the race is decided, so a body without a public address must not win it.
func mentionsIp(body string) bool {
	tokens := strings.FieldsFunc(body, func(r rune) bool {
		return !(r == '.' || r == ':' || '0' <= r && r <= '9' || 'a' <= r && r <= 'z' || 'A' <= r && r <= 'Z')
	})
	for _, token := range tokens {
		addr, err := netip.ParseAddr(token)
		if err != nil {
			continue
		}
		addr = addr.Unmap()
		if addr.IsGlobalUnicast() && !addr.IsPrivate() && !sharedAddressSpace.Contains(addr) {
			return true
		}
	}
	return false
}

var (
	outboundIpClaimsMu sync.Mutex
	outboundIpClaims   = map[*context.CancelFunc]uint64{}
)

// Only an older epoch's lookup is stale; two targets of one epoch can share a request.
func claimOutboundIp(epoch uint64, cancel context.CancelFunc) func() {
	claim := &cancel
	outboundIpClaimsMu.Lock()
	for other, otherEpoch := range outboundIpClaims {
		if otherEpoch < epoch {
			(*other)()
			delete(outboundIpClaims, other)
		}
	}
	outboundIpClaims[claim] = epoch
	outboundIpClaimsMu.Unlock()
	return func() {
		outboundIpClaimsMu.Lock()
		delete(outboundIpClaims, claim)
		outboundIpClaimsMu.Unlock()
	}
}
