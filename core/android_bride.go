//go:build android && cgo

package main

/*
#include <stdlib.h>

typedef void (*release_object_func)(void *obj);

typedef void (*protect_func)(void *tun_interface, int fd);

typedef const char* (*resolve_process_func)(void *tun_interface, int protocol, const char *source, const char *target, int uid);

typedef const char* (*resolve_owner_func)(void *tun_interface, int protocol, const char *source, const char *target, int uid);

typedef void (*invoke_callback_func)(void *callback, const char *data);

typedef void (*event_listener_func)(void *listener, const char *data);

static void protect(protect_func fn, void *tun_interface, int fd) {
    if (fn) {
        fn(tun_interface, fd);
    }
}

static const char* resolve_process(resolve_process_func fn, void *tun_interface, int protocol, const char *source, const char *target, int uid) {
    if (fn) {
        return fn(tun_interface, protocol, source, target, uid);
    }
    return NULL;
}

static const char* resolve_owner(resolve_owner_func fn, void *tun_interface, int protocol, const char *source, const char *target, int uid) {
    if (fn) {
        return fn(tun_interface, protocol, source, target, uid);
    }
    return NULL;
}

static void release_object(release_object_func fn, void *obj) {
    if (fn) {
        return fn(obj);
    }
}

static void invoke_callback(invoke_callback_func fn, void *callback, const char *data) {
    if (fn) {
        fn(callback, data);
    }
}

static void dispatch_event(event_listener_func fn, void *listener, const char *data) {
    if (fn) {
        fn(listener, data);
    }
}
*/
import "C"
import (
	"sync"
	"sync/atomic"
	"unsafe"
)

var (
	callbacksMu     sync.RWMutex
	globalCallbacks struct {
		releaseObjectFunc  C.release_object_func
		protectFunc        C.protect_func
		resolveProcessFunc C.resolve_process_func
		resolveOwnerFunc   C.resolve_owner_func
		invokeCallbackFunc C.invoke_callback_func
		eventListenerFunc  C.event_listener_func
	}

	eventListenerMu  sync.Mutex
	eventListener    unsafe.Pointer
	eventListenerSet atomic.Bool
)

func Protect(callback unsafe.Pointer, fd int) {
	callbacksMu.RLock()
	fn := globalCallbacks.protectFunc
	callbacksMu.RUnlock()
	if fn != nil {
		C.protect(fn, callback, C.int(fd))
	}
}

func ResolveProcess(callback unsafe.Pointer, protocol int, source, target string, uid int) string {
	callbacksMu.RLock()
	fn := globalCallbacks.resolveProcessFunc
	callbacksMu.RUnlock()
	if fn == nil {
		return ""
	}
	s := C.CString(source)
	defer C.free(unsafe.Pointer(s))
	t := C.CString(target)
	defer C.free(unsafe.Pointer(t))
	res := C.resolve_process(fn, callback, C.int(protocol), s, t, C.int(uid))
	if res == nil {
		return ""
	}
	defer C.free(unsafe.Pointer(res))
	return C.GoString(res)
}

// ResolveOwner asks Android for the socket owner as structured JSON: a known
// uid with every shared package, an explicit unknown answer, or an API error.
func ResolveOwner(callback unsafe.Pointer, protocol int, source, target string, uid int) string {
	callbacksMu.RLock()
	fn := globalCallbacks.resolveOwnerFunc
	callbacksMu.RUnlock()
	if fn == nil {
		return ""
	}
	s := C.CString(source)
	defer C.free(unsafe.Pointer(s))
	t := C.CString(target)
	defer C.free(unsafe.Pointer(t))
	res := C.resolve_owner(fn, callback, C.int(protocol), s, t, C.int(uid))
	if res == nil {
		return ""
	}
	defer C.free(unsafe.Pointer(res))
	return C.GoString(res)
}

func releaseObject(callback unsafe.Pointer) {
	callbacksMu.RLock()
	fn := globalCallbacks.releaseObjectFunc
	callbacksMu.RUnlock()
	if fn == nil {
		return
	}
	C.release_object(fn, callback)
}

func invokeCallback(callback unsafe.Pointer, data string) {
	callbacksMu.RLock()
	fn := globalCallbacks.invokeCallbackFunc
	callbacksMu.RUnlock()
	if fn == nil || callback == nil {
		return
	}
	s := C.CString(data)
	defer C.free(unsafe.Pointer(s))
	C.invoke_callback(fn, callback, s)
}

func emitEvent(data string) {
	// Hold eventListenerMu across the dispatch so setEventListener cannot
	// releaseObject (DeleteGlobalRef) the listener while it is being invoked.
	// The native callback only schedules async work and returns immediately,
	// so holding the lock here does not risk a re-entrant deadlock.
	eventListenerMu.Lock()
	defer eventListenerMu.Unlock()
	listener := eventListener
	if listener == nil {
		return
	}
	callbacksMu.RLock()
	fn := globalCallbacks.eventListenerFunc
	callbacksMu.RUnlock()
	if fn == nil {
		return
	}
	s := C.CString(data)
	defer C.free(unsafe.Pointer(s))
	C.dispatch_event(fn, listener, s)
}

//export registerCallbacks
func registerCallbacks(
	invokeCallbackFunc C.invoke_callback_func,
	eventListenerFunc C.event_listener_func,
	markSocketFunc C.protect_func,
	resolveProcessFunc C.resolve_process_func,
	resolveOwnerFunc C.resolve_owner_func,
	releaseObjectFunc C.release_object_func,
) {
	callbacksMu.Lock()
	globalCallbacks.invokeCallbackFunc = invokeCallbackFunc
	globalCallbacks.eventListenerFunc = eventListenerFunc
	globalCallbacks.protectFunc = markSocketFunc
	globalCallbacks.resolveProcessFunc = resolveProcessFunc
	globalCallbacks.resolveOwnerFunc = resolveOwnerFunc
	globalCallbacks.releaseObjectFunc = releaseObjectFunc
	callbacksMu.Unlock()
	startDiagnosticLog()
}

// hasEventListener lets sendMessage skip the JSON marshal entirely when nobody
// is attached (emitEvent would drop the payload after the fact anyway).
func hasEventListener() bool {
	return eventListenerSet.Load()
}

//export setEventListener
func setEventListener(listener unsafe.Pointer) {
	// Release the previous global ref while still holding the mutex so it cannot
	// race a concurrent emitEvent dispatching on prev.
	eventListenerMu.Lock()
	prev := eventListener
	eventListener = listener
	eventListenerSet.Store(listener != nil)
	if prev != nil {
		releaseObject(prev)
	}
	eventListenerMu.Unlock()
	// nil means no UI is attached anymore — either a deliberate shutdown or the
	// binder DeathRecipient firing after the :app process died. Drop to background
	// cadence as well: if the UI died before Dart's lifecycle handler could send
	// setUiActive(false), the flag would stay true forever — the request forwarder
	// kept polling every 4s and touchProviders kept every url-test provider warm,
	// pinging the whole node list over the radio with no UI to look at it. Any new
	// UI re-asserts true on attach (AppStateManager initState + resumed).
	if listener == nil {
		handleSetUiActive(false)
	}
}
