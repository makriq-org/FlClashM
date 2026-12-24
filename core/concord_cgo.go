//go:build cgo

package main

/*
#cgo LDFLAGS: -ldl

#include <dlfcn.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

extern bool goConcordDeliver(uintptr_t ctx, const uint8_t *data, size_t len);
extern void goConcordRelease(uintptr_t ctx);
extern bool goConcordProtect(uintptr_t ctx, int32_t fd);
extern int32_t goConcordResolveUID(uintptr_t ctx, int32_t protocol, const char *source, const char *target);
extern size_t goConcordResolvePackage(uintptr_t ctx, int32_t uid, uint8_t *buffer, size_t capacity);
extern void goConcordHostRelease(uintptr_t ctx);

typedef struct {
    void *context;
    bool (*protect)(void *context, int32_t fd);
    int32_t (*resolve_uid)(void *context, int32_t protocol, const char *source, const char *target);
    size_t (*resolve_package)(void *context, int32_t uid, uint8_t *buffer, size_t capacity);
    void (*release)(void *context);
} ConcordPlatformHost;

typedef int32_t (*concord_start_fn)(void (*on_thread_start)(void *), void *context);
typedef int32_t (*concord_set_platform_host_fn)(const ConcordPlatformHost *host);
typedef uint64_t (*concord_open_callback_fn)(
    bool (*deliver)(void *, const uint8_t *, size_t),
    void *context,
    void (*release)(void *)
);
typedef int32_t (*concord_send_fn)(uint64_t session, const uint8_t *data, size_t len);
typedef void (*concord_close_fn)(uint64_t session);
typedef uint64_t (*concord_adopt_fd_fn)(int32_t fd);

typedef struct {
    void *handle;
    concord_start_fn start;
    concord_set_platform_host_fn set_platform_host;
    concord_open_callback_fn open_callback;
    concord_send_fn send;
    concord_close_fn close;
    concord_adopt_fd_fn adopt_fd;
} ConcordAPI;

static bool cConcordDeliver(void *ctx, const uint8_t *data, size_t len) {
    return goConcordDeliver((uintptr_t)ctx, data, len);
}

static void cConcordRelease(void *ctx) {
    goConcordRelease((uintptr_t)ctx);
}

static bool cConcordProtect(void *ctx, int32_t fd) {
    return goConcordProtect((uintptr_t)ctx, fd);
}

static int32_t cConcordResolveUID(void *ctx, int32_t protocol, const char *source, const char *target) {
    return goConcordResolveUID((uintptr_t)ctx, protocol, source, target);
}

static size_t cConcordResolvePackage(void *ctx, int32_t uid, uint8_t *buffer, size_t capacity) {
    return goConcordResolvePackage((uintptr_t)ctx, uid, buffer, capacity);
}

static void cConcordHostRelease(void *ctx) {
    goConcordHostRelease((uintptr_t)ctx);
}

static int concord_load_api(const char *path, ConcordAPI *api, char **err_out) {
    void *handle = NULL;
    if (path != NULL && path[0] != '\0') {
        handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    } else {
        handle = RTLD_DEFAULT;
    }
    if (handle == NULL && path != NULL && path[0] != '\0') {
        const char *msg = dlerror();
        if (err_out != NULL && msg != NULL) {
            *err_out = (char *)msg;
        }
        return -1;
    }
    api->handle = handle;
    api->start = (concord_start_fn)dlsym(handle, "concord_start");
    api->set_platform_host = (concord_set_platform_host_fn)dlsym(handle, "concord_set_platform_host");
    api->open_callback = (concord_open_callback_fn)dlsym(handle, "concord_open_callback");
    api->send = (concord_send_fn)dlsym(handle, "concord_send");
    api->close = (concord_close_fn)dlsym(handle, "concord_close");
    api->adopt_fd = (concord_adopt_fd_fn)dlsym(handle, "concord_adopt_fd");
    if (!api->start || !api->open_callback || !api->send || !api->close) {
        const char *msg = dlerror();
        if (err_out != NULL && msg != NULL) {
            *err_out = (char *)msg;
        }
        if (path != NULL && path[0] != '\0' && handle != NULL) {
            dlclose(handle);
        }
        return -1;
    }
    return 0;
}

static int32_t concord_call_start(const ConcordAPI *api) {
    return api->start(NULL, NULL);
}

static int32_t concord_call_set_platform_host(const ConcordAPI *api, uintptr_t ctx) {
    if (!api->set_platform_host) {
        return 0;
    }
    if (ctx == 0) {
        return api->set_platform_host(NULL);
    }
    ConcordPlatformHost host;
    host.context = (void *)ctx;
    host.protect = cConcordProtect;
    host.resolve_uid = cConcordResolveUID;
    host.resolve_package = cConcordResolvePackage;
    host.release = cConcordHostRelease;
    return api->set_platform_host(&host);
}

static uint64_t concord_call_open(const ConcordAPI *api, uintptr_t ctx) {
    return api->open_callback(cConcordDeliver, (void *)ctx, cConcordRelease);
}

static int32_t concord_call_send(const ConcordAPI *api, uint64_t session, const uint8_t *data, size_t len) {
    return api->send(session, data, len);
}

static void concord_call_close(const ConcordAPI *api, uint64_t session) {
    api->close(session);
}

static uint64_t concord_call_adopt_fd(const ConcordAPI *api, int32_t fd) {
    if (!api->adopt_fd) {
        return 0;
    }
    return api->adopt_fd(fd);
}
*/
import "C"

import (
	"errors"
	"fmt"
	"os"
	"sync"
	"sync/atomic"
	"unsafe"
)

type cgoConcordDriver struct {
	mu     sync.Mutex
	loaded bool
	api    C.ConcordAPI
}

var sharedCgoConcordDriver = &cgoConcordDriver{}

func defaultConcordDriver() concordDriver {
	return sharedCgoConcordDriver
}

func (d *cgoConcordDriver) ensureLoaded() error {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.loaded {
		return nil
	}
	candidates := []string{}
	if envPath := os.Getenv("CONCORD_LIB_PATH"); envPath != "" {
		candidates = append(candidates, envPath)
	}
	// Check already-loaded symbols first (e.g. Android System.loadLibrary("concord")),
	// then explicit dlopen("libconcord.so").
	candidates = append(candidates, "", "libconcord.so")

	var lastErr string
	for _, candidate := range candidates {
		var cPath *C.char
		if candidate != "" {
			cPath = C.CString(candidate)
		}
		var errStr *C.char
		rc := C.concord_load_api(cPath, &d.api, &errStr)
		if cPath != nil {
			C.free(unsafe.Pointer(cPath))
		}
		if rc == 0 {
			d.loaded = true
			return nil
		}
		if errStr != nil {
			lastErr = C.GoString(errStr)
		}
	}
	if lastErr != "" {
		return fmt.Errorf("%w: %s", errConcordUnavailable, lastErr)
	}
	return errConcordUnavailable
}

func (d *cgoConcordDriver) Start() error {
	if err := d.ensureLoaded(); err != nil {
		return err
	}
	if rc := C.concord_call_start(&d.api); rc != 0 {
		return fmt.Errorf("concord_start failed (%d)", int(rc))
	}
	return nil
}

func (d *cgoConcordDriver) SetPlatformHost(host *concordPlatformCallbacks) error {
	if err := d.ensureLoaded(); err != nil {
		return err
	}
	var handle uintptr
	if host != nil {
		handle = registerConcordPlatformHost(host)
	}
	if rc := C.concord_call_set_platform_host(&d.api, C.uintptr_t(handle)); rc != 0 {
		// Concord releases the host via release callback on -1, so no manual unregister needed here.
		return fmt.Errorf("concord_set_platform_host failed (%d)", int(rc))
	}
	return nil
}

func (d *cgoConcordDriver) Open(deliver func(data []byte) bool, release func()) (concordSession, error) {
	if err := d.ensureLoaded(); err != nil {
		return nil, err
	}
	handle := registerConcordSessionCallbacks(&concordSessionCallbacks{
		deliver: deliver,
		release: release,
	})
	sessionID := uint64(C.concord_call_open(&d.api, C.uintptr_t(handle)))
	if sessionID == 0 {
		// concord_open_callback invokes release immediately when it returns 0.
		return nil, errors.New("concord_open_callback returned 0 (core not started)")
	}
	return &cgoConcordSession{
		api: &d.api,
		id:  sessionID,
	}, nil
}

func (d *cgoConcordDriver) AdoptFD(fd int) (uint64, error) {
	if err := d.ensureLoaded(); err != nil {
		return 0, err
	}
	handle := uint64(C.concord_call_adopt_fd(&d.api, C.int32_t(fd)))
	if handle == 0 {
		return 0, errors.New("concord_adopt_fd returned 0")
	}
	return handle, nil
}

type cgoConcordSession struct {
	api    *C.ConcordAPI
	id     uint64
	closed atomic.Bool
}

func (s *cgoConcordSession) Send(data []byte) error {
	if s.closed.Load() {
		return errors.New("concord session is closed")
	}
	var ptr *C.uint8_t
	if len(data) > 0 {
		ptr = (*C.uint8_t)(unsafe.Pointer(&data[0]))
	}
	rc := C.concord_call_send(s.api, C.uint64_t(s.id), ptr, C.size_t(len(data)))
	if rc == 0 {
		return errors.New("concord_send rejected message (session closed)")
	}
	return nil
}

func (s *cgoConcordSession) Close() {
	if s.closed.CompareAndSwap(false, true) {
		C.concord_call_close(s.api, C.uint64_t(s.id))
	}
}
