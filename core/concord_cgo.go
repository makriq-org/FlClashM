//go:build cgo

package main

/*
#cgo LDFLAGS: -ldl

#include <dlfcn.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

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
    int owns_handle;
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

static void concord_copy_err(char *err_buf, size_t err_buf_len, const char *msg) {
    if (err_buf == NULL || err_buf_len == 0) {
        return;
    }
    if (msg == NULL) {
        err_buf[0] = '\0';
        return;
    }
    snprintf(err_buf, err_buf_len, "%s", msg);
}

static int concord_load_api(const char *path, ConcordAPI *api, char *err_buf, size_t err_buf_len) {
    memset(api, 0, sizeof(*api));
    concord_copy_err(err_buf, err_buf_len, NULL);

    void *handle = NULL;
    int owns_handle = 0;
    if (path != NULL && path[0] != '\0') {
        handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
        owns_handle = 1;
    } else {
        handle = RTLD_DEFAULT;
    }
    if (owns_handle && handle == NULL) {
        concord_copy_err(err_buf, err_buf_len, dlerror());
        return -1;
    }

    dlerror();
    api->handle = handle;
    api->owns_handle = owns_handle;
    api->start = (concord_start_fn)dlsym(handle, "concord_start");
    api->open_callback = (concord_open_callback_fn)dlsym(handle, "concord_open_callback");
    api->send = (concord_send_fn)dlsym(handle, "concord_send");
    api->close = (concord_close_fn)dlsym(handle, "concord_close");
    if (!api->start || !api->open_callback || !api->send || !api->close) {
        const char *missing = !api->start ? "concord_start"
            : !api->open_callback ? "concord_open_callback"
            : !api->send ? "concord_send" : "concord_close";
        const char *dl_err = dlerror();
        if (dl_err != NULL && dl_err[0] != '\0') {
            concord_copy_err(err_buf, err_buf_len, dl_err);
        } else if (err_buf != NULL && err_buf_len > 0) {
            snprintf(err_buf, err_buf_len, "missing required symbol: %s", missing);
        }
        if (owns_handle && handle != NULL) {
            dlclose(handle);
        }
        memset(api, 0, sizeof(*api));
        return -1;
    }
    api->set_platform_host = (concord_set_platform_host_fn)dlsym(handle, "concord_set_platform_host");
    api->adopt_fd = (concord_adopt_fd_fn)dlsym(handle, "concord_adopt_fd");
    return 0;
}

static void concord_unload_api(ConcordAPI *api) {
    if (api == NULL) {
        return;
    }
    if (api->owns_handle && api->handle != NULL) {
        dlclose(api->handle);
    }
    memset(api, 0, sizeof(*api));
}

static int32_t concord_call_start(const ConcordAPI *api) {
    return api->start(NULL, NULL);
}

static bool concord_has_platform_host(const ConcordAPI *api) {
    return api != NULL && api->set_platform_host != NULL;
}

static bool concord_has_adopt_fd(const ConcordAPI *api) {
    return api != NULL && api->adopt_fd != NULL;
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
	"syscall"
	"unsafe"
)

type cgoConcordDriver struct {
	mu     sync.Mutex
	loaded bool
	// Allocated in C memory (C.calloc) so passing it to C functions never triggers
	// Go's cgo pointer checker on a global .data/.bss address.
	api *C.ConcordAPI
}

var sharedCgoConcordDriver = &cgoConcordDriver{}

func defaultConcordDriver() concordDriver {
	return sharedCgoConcordDriver
}

func (d *cgoConcordDriver) ensureLoaded() (*C.ConcordAPI, error) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.loaded && d.api != nil {
		return d.api, nil
	}

	api := (*C.ConcordAPI)(C.calloc(1, C.sizeof_ConcordAPI))
	if api == nil {
		return nil, errors.New("failed to allocate ConcordAPI")
	}

	const errBufSize = 512
	errBuf := (*C.char)(C.malloc(errBufSize))
	if errBuf == nil {
		C.free(unsafe.Pointer(api))
		return nil, errors.New("failed to allocate dlerror buffer")
	}
	defer C.free(unsafe.Pointer(errBuf))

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
		rc := C.concord_load_api(cPath, api, errBuf, errBufSize)
		if cPath != nil {
			C.free(unsafe.Pointer(cPath))
		}
		if rc == 0 {
			d.api = api
			d.loaded = true
			return d.api, nil
		}
		if msg := C.GoString(errBuf); msg != "" {
			lastErr = msg
		}
	}

	C.free(unsafe.Pointer(api))
	if lastErr != "" {
		return nil, fmt.Errorf("%w: %s", errConcordUnavailable, lastErr)
	}
	return nil, errConcordUnavailable
}

func (d *cgoConcordDriver) unloadForTest() {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.api != nil {
		C.concord_unload_api(d.api)
		C.free(unsafe.Pointer(d.api))
		d.api = nil
	}
	d.loaded = false
}

func (d *cgoConcordDriver) Start() error {
	api, err := d.ensureLoaded()
	if err != nil {
		return err
	}
	if rc := C.concord_call_start(api); rc != 0 {
		return fmt.Errorf("concord_start failed (%d)", int(rc))
	}
	return nil
}

func (d *cgoConcordDriver) SetPlatformHost(host *concordPlatformCallbacks) error {
	api, err := d.ensureLoaded()
	if err != nil {
		return err
	}
	if !bool(C.concord_has_platform_host(api)) {
		return nil
	}
	var handle uintptr
	if host != nil {
		handle = registerConcordPlatformHost(host)
	}
	if rc := C.concord_call_set_platform_host(api, C.uintptr_t(handle)); rc != 0 {
		// Concord releases the host via release callback on -1, so no manual unregister needed here.
		return fmt.Errorf("concord_set_platform_host failed (%d)", int(rc))
	}
	return nil
}

func (d *cgoConcordDriver) Open(deliver func(data []byte) bool, release func()) (concordSession, error) {
	api, err := d.ensureLoaded()
	if err != nil {
		return nil, err
	}
	handle := registerConcordSessionCallbacks(&concordSessionCallbacks{
		deliver: deliver,
		release: release,
	})
	sessionID := uint64(C.concord_call_open(api, C.uintptr_t(handle)))
	if sessionID == 0 {
		// concord_open_callback invokes release immediately when it returns 0.
		return nil, errors.New("concord_open_callback returned 0 (core not started)")
	}
	return &cgoConcordSession{
		api: api,
		id:  sessionID,
	}, nil
}

func (d *cgoConcordDriver) AdoptFD(fd int) (uint64, error) {
	api, err := d.ensureLoaded()
	if err != nil {
		if fd >= 0 {
			_ = syscall.Close(fd)
		}
		return 0, err
	}
	if !bool(C.concord_has_adopt_fd(api)) {
		if fd >= 0 {
			_ = syscall.Close(fd)
		}
		return 0, errors.New("concord_adopt_fd symbol unavailable")
	}
	// concord_adopt_fd takes ownership of fd and closes it on error or teardown.
	handle := uint64(C.concord_call_adopt_fd(api, C.int32_t(fd)))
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
	var cBuf unsafe.Pointer
	var ptr *C.uint8_t
	if len(data) > 0 {
		cBuf = C.CBytes(data)
		defer C.free(cBuf)
		ptr = (*C.uint8_t)(cBuf)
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
