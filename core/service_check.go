package main

import (
	"context"
	"errors"
	"net/http"
	"strings"
	"sync"
	"time"
)

const (
	serviceCheckConcurrency  = 4
	serviceSweepBudgetFactor = 6

	serviceHtmlMaxBody  = 512 * 1024
	serviceSmallMaxBody = 16 * 1024

	// Gemini's region sits past 800 KiB, Prime Video's at times past 4 MiB.
	serviceScanMaxBody = 8 * 1024 * 1024
)

// Statuses a check reports. Dart maps each to a localized label, so these
// strings are part of the contract and cannot be reworded on one side alone.
const (
	serviceAvailable         = "available"
	serviceUnavailable       = "unavailable"
	serviceRestricted        = "restricted"
	serviceDisallowedIsp     = "disallowed-isp"
	serviceBlocked           = "blocked"
	serviceUnsupportedRegion = "unsupported-region"
	serviceOriginalsOnly     = "originals-only"
	serviceComingSoon        = "coming-soon"
	serviceTimeout           = "timeout"
	serviceFailed            = "failed"
)

// Services natively implemented inside Concord's probe.services RPC.
var concordNativeServices = map[string]bool{
	"google":      true,
	"github":      true,
	"youtube":     true,
	"chatgpt":     true,
	"claude":      true,
	"gemini":      true,
	"netflix":     true,
	"disney-plus": true,
	"prime-video": true,
	"spotify":     true,
	"tiktok":      true,
	"discord":     true,
}

// An empty Names runs every check.
type ServiceCheckParams struct {
	ProxyName string   `json:"proxy-name"`
	Names     []string `json:"names"`
	Timeout   int64    `json:"timeout"`
}

// runServiceCheck stamps Name; a blank Status means a rule has yet to judge it.
type ServiceCheckItem struct {
	Name         string   `json:"name"`
	Status       string   `json:"status"`
	Region       string   `json:"region,omitempty"`
	Delay        int64    `json:"delay,omitempty"`
	Chains       []string `json:"chains,omitempty"`
	CheckedAt    int64    `json:"checked-at"`
	CoreEpoch    uint64   `json:"core-epoch"`
	PicksVersion uint64   `json:"picks-version"`
}

var (
	serviceCheckSlots = make(slots, serviceCheckConcurrency)

	serviceClaimsMu sync.Mutex
	serviceClaims   = map[string]*context.CancelFunc{}
)

type serviceEnv struct {
	ctx       context.Context
	proxyName string
	timeout   time.Duration
}

func (e serviceEnv) get(url string, maxBody int64) *ProbeResult {
	return e.send(probeRequest{method: http.MethodGet, url: url, maxBody: maxBody})
}

func (e serviceEnv) scan(url string, until func(tail string) bool) *ProbeResult {
	return e.send(probeRequest{method: http.MethodGet, url: url, maxBody: serviceScanMaxBody, until: until})
}

func (e serviceEnv) send(req probeRequest) *ProbeResult {
	req.proxyName = e.proxyName
	req.timeout = e.timeout
	headers := map[string]string{"User-Agent": browserUserAgent}
	for name, value := range req.headers {
		headers[name] = value
	}
	req.headers = headers
	return runProbe(e.ctx, req)
}

type serviceChecker struct {
	name  string
	check func(serviceEnv) ServiceCheckItem
}

var serviceCheckers = []serviceChecker{
	{name: "google", check: checkReachable("https://www.google.com/generate_204")},
	{name: "github", check: checkReachable("https://github.com/")},
	{name: "youtube", check: checkYouTubePremium},
	{name: "chatgpt", check: checkChatGpt},
	{name: "claude", check: checkClaude},
	{name: "gemini", check: checkGemini},
	{name: "netflix", check: checkNetflix},
	{name: "disney-plus", check: checkDisneyPlus},
	{name: "prime-video", check: checkPrimeVideo},
	{name: "spotify", check: checkSpotify},
	{name: "tiktok", check: checkTikTok},
	{name: "discord", check: checkDiscord},
	{name: "gosuslugi", check: checkReachableUntrusted("https://www.gosuslugi.ru/")},
	{name: "sberbank", check: checkReachableUntrusted("https://online.sberbank.ru/CSAFront/index.do")},
	{name: "vk", check: checkReachable("https://vk.com/")},
	{name: "yandex", check: checkReachable("https://ya.ru/")},
	{name: "kinopoisk", check: checkReachable("https://www.kinopoisk.ru/")},
}

func handleServiceCheck(params *ServiceCheckParams) []ServiceCheckItem {
	wanted := selectedCheckers(params.Names)
	items := make([]ServiceCheckItem, len(wanted))
	if len(wanted) == 0 {
		return items
	}

	timeout := timeoutFromMillis(params.Timeout, defaultProbeTimeout)
	ctx, cancel := context.WithTimeout(context.Background(), timeout*serviceSweepBudgetFactor)
	defer cancel()

	contexts, release := claimServices(ctx, wanted)
	defer release()

	epoch, picksVersion := routeStamp()
	useConcord := engine.Connected() && params.ProxyName != "" && lookupTestProxy(params.ProxyName) == nil

	var concordIndices []int
	var goIndices []int
	for i, checker := range wanted {
		if useConcord && concordNativeServices[checker.name] {
			concordIndices = append(concordIndices, i)
		} else {
			goIndices = append(goIndices, i)
		}
	}

	var running sync.WaitGroup
	for _, idx := range concordIndices {
		name := wanted[idx].name
		granted := serviceCheckSlots.acquire(contexts[idx])
		running.Add(1)
		go func(index int, serviceName string, granted bool) {
			defer running.Done()
			if granted {
				defer serviceCheckSlots.release()
			}
			serviceCtx := contexts[index]
			if serviceCtx.Err() != nil {
				items[index] = ServiceCheckItem{
					Name:         serviceName,
					Status:       serviceFailed,
					CheckedAt:    time.Now().UnixMilli(),
					CoreEpoch:    epoch,
					PicksVersion: picksVersion,
				}
				return
			}
			concordItems, err := engine.ProbeServices(serviceCtx, params.ProxyName, []string{serviceName}, uint64(timeout.Milliseconds()))
			if err == nil {
				for _, ci := range concordItems {
					if ci.Name == serviceName {
						items[index] = ServiceCheckItem{
							Name:         ci.Name,
							Status:       ci.Status,
							Region:       ci.Region,
							Delay:        ci.Delay,
							Chains:       ci.Chains,
							CheckedAt:    ci.CheckedAt,
							CoreEpoch:    epoch,
							PicksVersion: picksVersion,
						}
						return
					}
				}
			}
			status := serviceFailed
			if errors.Is(err, context.DeadlineExceeded) {
				status = serviceTimeout
			}
			items[index] = ServiceCheckItem{
				Name:         serviceName,
				Status:       status,
				CheckedAt:    time.Now().UnixMilli(),
				CoreEpoch:    epoch,
				PicksVersion: picksVersion,
			}
		}(idx, name, granted)
	}

	for _, index := range goIndices {
		checker := wanted[index]
		granted := serviceCheckSlots.acquire(contexts[index])
		running.Add(1)
		go func(index int, checker serviceChecker) {
			defer running.Done()
			if granted {
				defer serviceCheckSlots.release()
			}
			items[index] = runServiceCheck(contexts[index], checker, params.ProxyName, timeout)
		}(index, checker)
	}
	running.Wait()
	return items
}

func runServiceCheck(ctx context.Context, checker serviceChecker, proxyName string, timeout time.Duration) (item ServiceCheckItem) {
	epoch, picksVersion := routeStamp()
	item = ServiceCheckItem{Status: serviceFailed}
	defer func() {
		if recovered := recover(); recovered != nil {
			item = ServiceCheckItem{Status: serviceFailed}
		}
		item.Name = checker.name
		item.CheckedAt = time.Now().UnixMilli()
		item.CoreEpoch = epoch
		item.PicksVersion = picksVersion
	}()
	if ctx.Err() != nil {
		return item
	}
	env := serviceEnv{ctx: ctx, proxyName: proxyName, timeout: timeout}
	item = checker.check(env)
	if item.Status == serviceTimeout && hasBudget(ctx, timeout) {
		item = checker.check(env)
	}
	return item
}

func claimServices(parent context.Context, checkers []serviceChecker) ([]context.Context, func()) {
	contexts := make([]context.Context, len(checkers))
	claimed := make(map[string]context.Context, len(checkers))
	var releases []func()
	for index, checker := range checkers {
		ctx, ok := claimed[checker.name]
		if !ok {
			var release func()
			ctx, release = claimService(parent, checker.name)
			claimed[checker.name] = ctx
			releases = append(releases, release)
		}
		contexts[index] = ctx
	}
	return contexts, func() {
		for _, release := range releases {
			release()
		}
	}
}

func claimService(parent context.Context, name string) (context.Context, func()) {
	ctx, cancel := context.WithCancel(parent)
	claim := &cancel
	serviceClaimsMu.Lock()
	if previous := serviceClaims[name]; previous != nil {
		(*previous)()
	}
	serviceClaims[name] = claim
	serviceClaimsMu.Unlock()
	return ctx, func() {
		cancel()
		serviceClaimsMu.Lock()
		if serviceClaims[name] == claim {
			delete(serviceClaims, name)
		}
		serviceClaimsMu.Unlock()
	}
}

func hasBudget(ctx context.Context, timeout time.Duration) bool {
	deadline, ok := ctx.Deadline()
	return !ok || time.Until(deadline) >= timeout
}

func selectedCheckers(names []string) []serviceChecker {
	if len(names) == 0 {
		return serviceCheckers
	}
	wanted := make([]serviceChecker, 0, len(names))
	for _, name := range names {
		for _, checker := range serviceCheckers {
			if checker.name == name {
				wanted = append(wanted, checker)
				break
			}
		}
	}
	return wanted
}

func checkReachable(url string) func(serviceEnv) ServiceCheckItem {
	return func(env serviceEnv) ServiceCheckItem {
		return reachableItem(env.get(url, 0))
	}
}

func checkReachableUntrusted(url string) func(serviceEnv) ServiceCheckItem {
	return func(env serviceEnv) ServiceCheckItem {
		return reachableItem(env.send(probeRequest{url: url, insecure: true}))
	}
}

func reachableItem(result *ProbeResult) ServiceCheckItem {
	item := itemFrom(result)
	if item.Status != "" {
		return item
	}
	item.Status = statusFromCode(result.StatusCode)
	return item
}

func itemFrom(result *ProbeResult) ServiceCheckItem {
	if result == nil {
		return ServiceCheckItem{Status: serviceFailed}
	}
	item := ServiceCheckItem{Delay: result.Delay, Chains: result.Chains}
	switch result.Error {
	case "":
	case probeErrorTimeout:
		item.Status = serviceTimeout
		item.Delay = 0
	default:
		item.Status = serviceFailed
		item.Delay = 0
	}
	return item
}

func statusFromCode(code int) string {
	switch {
	case code >= 200 && code < 300:
		return serviceAvailable
	case code == http.StatusUnauthorized,
		code == http.StatusForbidden,
		code == http.StatusTooManyRequests,
		code == http.StatusUnavailableForLegalReasons:
		return serviceRestricted
	default:
		return serviceUnavailable
	}
}

func answered(item ServiceCheckItem, result *ProbeResult) bool {
	return item.Status == "" && result != nil
}

func bodyContains(result *ProbeResult, needles ...string) bool {
	if result.lowerBody == "" {
		result.lowerBody = strings.ToLower(result.Body)
	}
	for _, needle := range needles {
		if strings.Contains(result.lowerBody, needle) {
			return true
		}
	}
	return false
}

func traceValue(body string, key string) string {
	for _, line := range strings.Split(body, "\n") {
		if rest, found := strings.CutPrefix(line, key+"="); found {
			return strings.TrimSpace(rest)
		}
	}
	return ""
}
