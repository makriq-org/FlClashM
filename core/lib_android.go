//go:build android && cgo

package main

import "C"
import (
	"context"
	"core/isolation"
	"core/platform"
	"core/state"
	t "core/tun"
	"encoding/json"
	"errors"
	"net"
	"net/netip"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
	"unsafe"

	"golang.org/x/sync/semaphore"
)

type TunHandler struct {
	callback unsafe.Pointer

	// Separate semaphores ensure slow process/owner lookups can never starve
	// VpnService.protect for new outbound sockets.
	protectLimit *semaphore.Weighted
	processLimit *semaphore.Weighted
	ownerLimit   *semaphore.Weighted
	packets      *isolation.PacketQueue
	closed       atomic.Bool

	uidPkgMu sync.RWMutex
	uidPkg   map[int]string
}

const (
	tunProtectSlots = 8
	tunProcessSlots = 4
	tunOwnerSlots   = 4
)

func (h *TunHandler) close() {
	h.closed.Store(true)
	activeTunHandler.CompareAndSwap(h, nil)
	if h.packets != nil {
		h.packets.Close()
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	drainedProtect := h.protectLimit == nil || h.protectLimit.Acquire(ctx, tunProtectSlots) == nil
	if drainedProtect && h.protectLimit != nil {
		defer h.protectLimit.Release(tunProtectSlots)
	}
	drainedProcess := h.processLimit == nil || h.processLimit.Acquire(ctx, tunProcessSlots) == nil
	if drainedProcess && h.processLimit != nil {
		defer h.processLimit.Release(tunProcessSlots)
	}
	drainedOwner := h.ownerLimit == nil || h.ownerLimit.Acquire(ctx, tunOwnerSlots) == nil
	if drainedOwner && h.ownerLimit != nil {
		defer h.ownerLimit.Release(tunOwnerSlots)
	}
	drained := drainedProtect && drainedProcess && drainedOwner
	if !drained {
		coreLogWarnf("TunHandler.close: drain timed out, leaking callback global ref to avoid use-after-free")
	}
	if drained {
		if h.callback != nil {
			releaseObject(h.callback)
		}
		h.callback = nil
	}
}

func (h *TunHandler) handleProtect(fd int) bool {
	if platform.ShouldBlockConnection() {
		return false
	}
	_ = h.protectLimit.Acquire(context.Background(), 1)
	defer h.protectLimit.Release(1)

	if h.closed.Load() {
		return false
	}

	Protect(h.callback, fd)
	return true
}

func (h *TunHandler) cacheUIDPackage(uid int, pkg string) {
	if uid < 0 || pkg == "" {
		return
	}
	h.uidPkgMu.Lock()
	if h.uidPkg == nil {
		h.uidPkg = make(map[int]string)
	}
	if len(h.uidPkg) > 1024 {
		h.uidPkg = make(map[int]string)
	}
	h.uidPkg[uid] = pkg
	h.uidPkgMu.Unlock()
}

func (h *TunHandler) resolveUIDForConcord(protocol int, source, target string) int {
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if err := h.ownerLimit.Acquire(ctx, 1); err != nil {
		return -1
	}
	defer h.ownerLimit.Release(1)
	if h.closed.Load() {
		return -1
	}

	uid := -1
	if version.Load() < 29 {
		srcAP, srcErr := netip.ParseAddrPort(source)
		dstAP, dstErr := netip.ParseAddrPort(target)
		protoName := "tcp"
		if protocol == syscall.IPPROTO_UDP {
			protoName = "udp"
		}
		if srcErr == nil && dstErr == nil {
			if found, err := platform.SocketOwnerFromProcFS(protoName, srcAP, dstAP); err == nil {
				uid = found
			}
		}
	}

	raw := ResolveOwner(h.callback, protocol, source, target, uid)
	if raw != "" {
		if owner, err := parseOwnerAnswer(raw); err == nil && owner.Known {
			if len(owner.Packages) > 0 {
				h.cacheUIDPackage(owner.UID, owner.Packages[0])
			}
			return owner.UID
		}
	}
	return uid
}

func (h *TunHandler) resolvePackageForConcord(uid int) string {
	if uid < 0 {
		return ""
	}
	h.uidPkgMu.RLock()
	pkg := h.uidPkg[uid]
	h.uidPkgMu.RUnlock()
	if pkg != "" {
		return pkg
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if err := h.processLimit.Acquire(ctx, 1); err != nil {
		return ""
	}
	defer h.processLimit.Release(1)
	if h.closed.Load() {
		return ""
	}
	pkg = ResolveProcess(h.callback, 0, "", "", uid)
	if pkg != "" {
		h.cacheUIDPackage(uid, pkg)
	}
	return pkg
}

type tunOwnerResolver struct{ handler *TunHandler }

func (r tunOwnerResolver) Resolve(protocol string, source, destination netip.AddrPort) (isolation.Owner, error) {
	handler := r.handler
	if handler == nil {
		return isolation.Owner{}, errors.New("tun owner resolver is not running")
	}
	return handler.resolveOwner(protocol, source, destination)
}

func (h *TunHandler) resolveOwner(protocol string, source, destination netip.AddrPort) (isolation.Owner, error) {
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if err := h.ownerLimit.Acquire(ctx, 1); err != nil {
		return isolation.Owner{}, err
	}
	defer h.ownerLimit.Release(1)
	if h.closed.Load() {
		return isolation.Owner{}, errors.New("tun is stopping")
	}
	ipProtocol := 0
	switch protocol {
	case "tcp":
		ipProtocol = syscall.IPPROTO_TCP
	case "udp":
		ipProtocol = syscall.IPPROTO_UDP
	default:
		return isolation.Owner{}, nil
	}
	uid := -1
	if version.Load() < 29 {
		var err error
		uid, err = platform.SocketOwnerFromProcFS(protocol, source, destination)
		if err != nil {
			return isolation.Owner{}, err
		}
		if uid < 0 {
			return isolation.Owner{}, nil
		}
	}
	raw := ResolveOwner(h.callback, ipProtocol, source.String(), destination.String(), uid)
	if raw == "" {
		return isolation.Owner{}, errors.New("connection owner lookup is unavailable")
	}
	return parseOwnerAnswer(raw)
}

func isolationCapability() string {
	callbacksMu.RLock()
	available := globalCallbacks.resolveOwnerFunc != nil
	callbacksMu.RUnlock()
	if !available {
		return "none"
	}
	if version.Load() < 29 {
		return "procfs"
	}
	return "android"
}

func clearIsolationGuard() {
	activeIsolationGuard.Store(nil)
}

var (
	activeTunHandler atomic.Pointer[TunHandler]
	tunLock          sync.Mutex
	runTime          *time.Time
	tunHandler       *TunHandler
)

func handleStopTun() {
	tunLock.Lock()
	defer tunLock.Unlock()
	runTime = nil
	tunUp.Store(false)
	if engine.Connected() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_ = engine.StopTun(ctx)
		cancel()
		_ = engine.SetPlatformHost(nil)
	}
	if tunHandler != nil {
		tunHandler.close()
		tunHandler = nil
	}
	clearIsolationGuard()
}

func handleStartTun(fd int, callback unsafe.Pointer) bool {
	tunLock.Lock()
	defer tunLock.Unlock()
	runTime = nil
	tunUp.Store(false)
	previous := tunHandler
	tunHandler = nil

	if fd != 0 {
		tunHandler = &TunHandler{
			callback:     callback,
			protectLimit: semaphore.NewWeighted(tunProtectSlots),
			processLimit: semaphore.NewWeighted(tunProcessSlots),
			ownerLimit:   semaphore.NewWeighted(tunOwnerSlots),
			packets:      isolation.NewPacketQueue(),
			uidPkg:       make(map[int]string),
		}
		activeTunHandler.Store(tunHandler)
		_ = engine.SetPlatformHost(&concordPlatformCallbacks{
			Protect:        tunHandler.handleProtect,
			ResolveUID:     tunHandler.resolveUIDForConcord,
			ResolvePackage: tunHandler.resolvePackageForConcord,
		})
	} else {
		_ = engine.SetPlatformHost(nil)
	}

	if previous != nil {
		if engine.Connected() {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			_ = engine.StopTun(ctx)
			cancel()
		}
		previous.close()
	}
	if fd == 0 {
		clearIsolationGuard()
	}

	runLock.Lock()
	if currentConfig == nil {
		runLock.Unlock()
		if fd != 0 {
			_ = syscall.Close(fd)
		}
		_ = engine.SetPlatformHost(nil)
		if tunHandler != nil {
			tunHandler.close()
			tunHandler = nil
		} else if callback != nil {
			releaseObject(callback)
		}
		clearIsolationGuard()
		return false
	}
	tunCfg := currentConfig.General.Tun
	ipv6Address := state.GetIpv6Address()
	if fd != 0 {
		guard := isolation.NewGuard(isolationPolicy(), tunOwnerResolver{handler: tunHandler})
		guard.SetCapability(isolationCapability())
		activeIsolationGuard.Store(guard)
	}
	runLock.Unlock()

	if fd != 0 {
		inheritedCfg, err := t.BuildInheritedConfig(tunCfg.MTU, ipv6Address, tunCfg.DNSHijack)
		if err != nil {
			coreLogErrorf("handleStartTun: BuildInheritedConfig failed: %v", err)
			_ = syscall.Close(fd)
			_ = engine.SetPlatformHost(nil)
			clearIsolationGuard()
			if tunHandler != nil {
				tunHandler.close()
				tunHandler = nil
			}
			return false
		}
		// concord_adopt_fd takes ownership of fd and closes it on error or teardown.
		handle, err := engine.AdoptFD(fd)
		if err != nil {
			coreLogErrorf("handleStartTun: concord_adopt_fd failed: %v", err)
			_ = engine.SetPlatformHost(nil)
			clearIsolationGuard()
			if tunHandler != nil {
				tunHandler.close()
				tunHandler = nil
			}
			return false
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		err = engine.StartInheritedTun(ctx, handle, inheritedCfg.MTU, inheritedCfg.Addresses, inheritedCfg.DNS)
		cancel()
		if err != nil {
			coreLogErrorf("handleStartTun: concord tun.start failed: %v", err)
			_ = engine.SetPlatformHost(nil)
			clearIsolationGuard()
			if tunHandler != nil {
				tunHandler.close()
				tunHandler = nil
			}
			return false
		}
		coreLogInfof("TUN started via concord (mtu=%d, addresses=%v)", inheritedCfg.MTU, inheritedCfg.Addresses)
	} else if callback != nil {
		releaseObject(callback)
	}

	now := time.Now()
	runTime = &now
	tunUp.Store(true)
	return true
}

func handleGetRunTime() string {
	tunLock.Lock()
	defer tunLock.Unlock()
	if runTime == nil {
		return ""
	}
	return strconv.FormatInt(runTime.UnixMilli(), 10)
}

func handleGetAndroidVpnOptions() string {
	runLock.RLock()
	defer runLock.RUnlock()
	if currentConfig == nil {
		return ""
	}
	mixedPort := currentConfig.General.MixedPort
	systemProxy := state.CurrentState.VpnProps.SystemProxy && mixedPort != 0
	options := state.AndroidVpnOptions{
		Enable:           state.CurrentState.VpnProps.Enable,
		Port:             mixedPort,
		Ipv4Address:      state.DefaultIpv4Address,
		Ipv6:             state.CurrentState.VpnProps.Ipv6,
		Ipv6Address:      state.GetIpv6Address(),
		AccessControl:    state.CurrentState.VpnProps.AccessControl,
		SystemProxy:      systemProxy,
		AllowBypass:      state.CurrentState.VpnProps.AllowBypass,
		RouteAddress:     currentConfig.General.Tun.RouteAddress,
		BypassDomain:     state.CurrentState.BypassDomain,
		DnsServerAddress: state.GetDnsServerAddress(),
		IncludePackage:   currentConfig.General.Tun.IncludePackage,
		ExcludePackage:   currentConfig.General.Tun.ExcludePackage,
		AppIsolation:     isolationOptions(isolationCapability()),
	}
	data, err := json.Marshal(options)
	if err != nil {
		coreLogErrorf("Error: %v", err)
		return ""
	}
	return string(data)
}

func handleUpdateDns(value string) {
	var dnsServers []string
	if err := json.Unmarshal([]byte(value), &dnsServers); err != nil {
		dnsServers = strings.Split(value, ",")
	}
	dnsServers = normalizeSystemDNSServers(dnsServers)
	go func() {
		coreLogInfof("[DNS] updateDns %s", value)
		if engine.Connected() {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			_ = engine.UpdateNetwork(ctx, dnsServers, false)
			_ = engine.ClearDNSCache(ctx)
			cancel()
		}
	}()
}

func normalizeSystemDNSServers(dnsServers []string) []string {
	normalized := make([]string, 0, len(dnsServers))
	for _, server := range dnsServers {
		server = strings.TrimSpace(server)
		if server == "" {
			continue
		}
		if _, _, err := net.SplitHostPort(server); err == nil {
			normalized = append(normalized, server)
			continue
		}
		normalized = append(normalized, net.JoinHostPort(server, "53"))
	}
	return normalized
}

func handleGetCurrentProfileName() string {
	runLock.RLock()
	defer runLock.RUnlock()
	if state.CurrentState == nil {
		return ""
	}
	return state.CurrentState.CurrentProfileName
}

func nextHandle(action *Action, result ActionResult) bool {
	switch action.Method {
	case getAndroidVpnOptionsMethod:
		result.success(handleGetAndroidVpnOptions())
		return true
	case updateDnsMethod:
		data, ok := action.Data.(string)
		if !ok {
			result.error("invalid data type")
			return true
		}
		handleUpdateDns(data)
		result.success(true)
		return true
	case getRunTimeMethod:
		result.success(handleGetRunTime())
		return true
	case getCurrentProfileNameMethod:
		result.success(handleGetCurrentProfileName())
		return true
	}
	return false
}

//export quickStart
func quickStart(initParamsChar *C.char, paramsChar *C.char, stateParamsChar *C.char, callback unsafe.Pointer) {
	paramsString := C.GoString(initParamsChar)
	bytes := []byte(C.GoString(paramsChar))
	stateParams := C.GoString(stateParamsChar)
	go func() {
		if !handleInitClash(paramsString) {
			invokeCallback(callback, "init error")
			return
		}
		handleSetState(stateParams)
		invokeCallback(callback, handleSetupConfig(bytes))
	}()
}

//export startTUN
func startTUN(fd C.int, callback unsafe.Pointer) bool {
	return handleStartTun(int(fd), callback)
}

//export getRunTime
func getRunTime() *C.char {
	return C.CString(handleGetRunTime())
}

//export stopTun
func stopTun() {
	handleStopTun()
}

//export getCurrentProfileName
func getCurrentProfileName() *C.char {
	return C.CString(handleGetCurrentProfileName())
}

//export getAndroidVpnOptions
func getAndroidVpnOptions() *C.char {
	return C.CString(handleGetAndroidVpnOptions())
}

//export setState
func setState(s *C.char) {
	paramsString := C.GoString(s)
	handleSetState(paramsString)
}

//export updateDns
func updateDns(s *C.char) {
	dnsList := C.GoString(s)
	handleUpdateDns(dnsList)
}

//export resetConnections
func resetConnections() {
	go func() {
		handleResetConnections()
		handleCloseConnections()
		coreLogInfof("[Network] connections reset after network change")
	}()
}
