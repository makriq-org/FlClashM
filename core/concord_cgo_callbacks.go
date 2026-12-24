//go:build cgo

package main

/*
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
*/
import "C"

import (
	"math"
	"sync"
	"sync/atomic"
	"unsafe"
)

type concordSessionCallbacks struct {
	deliver func(data []byte) bool
	release func()
}

var (
	concordHandleSeq atomic.Uintptr

	concordSessionsMu sync.RWMutex
	concordSessions   = map[uintptr]*concordSessionCallbacks{}

	concordHostsMu sync.RWMutex
	concordHosts   = map[uintptr]*concordPlatformCallbacks{}
)

func registerConcordSessionCallbacks(cb *concordSessionCallbacks) uintptr {
	id := concordHandleSeq.Add(1)
	concordSessionsMu.Lock()
	concordSessions[id] = cb
	concordSessionsMu.Unlock()
	return id
}

func unregisterConcordSessionCallbacks(id uintptr) *concordSessionCallbacks {
	concordSessionsMu.Lock()
	cb := concordSessions[id]
	delete(concordSessions, id)
	concordSessionsMu.Unlock()
	return cb
}

func registerConcordPlatformHost(cb *concordPlatformCallbacks) uintptr {
	id := concordHandleSeq.Add(1)
	concordHostsMu.Lock()
	concordHosts[id] = cb
	concordHostsMu.Unlock()
	return id
}

func unregisterConcordPlatformHost(id uintptr) {
	concordHostsMu.Lock()
	delete(concordHosts, id)
	concordHostsMu.Unlock()
}

//export goConcordDeliver
func goConcordDeliver(ctx C.uintptr_t, data *C.uint8_t, length C.size_t) C.bool {
	concordSessionsMu.RLock()
	cb := concordSessions[uintptr(ctx)]
	concordSessionsMu.RUnlock()
	if cb == nil || cb.deliver == nil {
		return C.bool(false)
	}
	var payload []byte
	if length > 0 && data != nil {
		if uint64(length) > math.MaxInt32 {
			return C.bool(false)
		}
		payload = C.GoBytes(unsafe.Pointer(data), C.int(length))
	}
	return C.bool(cb.deliver(payload))
}

//export goConcordRelease
func goConcordRelease(ctx C.uintptr_t) {
	cb := unregisterConcordSessionCallbacks(uintptr(ctx))
	if cb != nil && cb.release != nil {
		cb.release()
	}
}

//export goConcordProtect
func goConcordProtect(ctx C.uintptr_t, fd C.int32_t) C.bool {
	concordHostsMu.RLock()
	host := concordHosts[uintptr(ctx)]
	concordHostsMu.RUnlock()
	if host == nil || host.Protect == nil {
		return C.bool(false)
	}
	return C.bool(host.Protect(int(fd)))
}

//export goConcordResolveUID
func goConcordResolveUID(ctx C.uintptr_t, protocol C.int32_t, source *C.char, target *C.char) C.int32_t {
	concordHostsMu.RLock()
	host := concordHosts[uintptr(ctx)]
	concordHostsMu.RUnlock()
	if host == nil || host.ResolveUID == nil {
		return -1
	}
	src := ""
	if source != nil {
		src = C.GoString(source)
	}
	dst := ""
	if target != nil {
		dst = C.GoString(target)
	}
	return C.int32_t(host.ResolveUID(int(protocol), src, dst))
}

//export goConcordResolvePackage
func goConcordResolvePackage(ctx C.uintptr_t, uid C.int32_t, buffer *C.uint8_t, capacity C.size_t) C.size_t {
	concordHostsMu.RLock()
	host := concordHosts[uintptr(ctx)]
	concordHostsMu.RUnlock()
	if host == nil || host.ResolvePackage == nil {
		return 0
	}
	pkg := host.ResolvePackage(int(uid))
	if len(pkg) == 0 {
		return 0
	}
	if uint64(len(pkg)) <= uint64(capacity) && buffer != nil {
		dst := unsafe.Slice((*byte)(unsafe.Pointer(buffer)), len(pkg))
		copy(dst, pkg)
	}
	return C.size_t(len(pkg))
}

//export goConcordHostRelease
func goConcordHostRelease(ctx C.uintptr_t) {
	unregisterConcordPlatformHost(uintptr(ctx))
}
