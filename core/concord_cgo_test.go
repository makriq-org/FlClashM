//go:build cgo

package main

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"sync/atomic"
	"syscall"
	"testing"
	"time"
)

const testConcordShimSource = `
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    void *context;
    bool (*protect)(void *context, int32_t fd);
    int32_t (*resolve_uid)(void *context, int32_t protocol, const char *source, const char *target);
    size_t (*resolve_package)(void *context, int32_t uid, uint8_t *buffer, size_t capacity);
    void (*release)(void *context);
} ConcordPlatformHost;

typedef bool (*deliver_fn)(void *, const uint8_t *, size_t);
typedef void (*release_fn)(void *);

static deliver_fn g_deliver = NULL;
static void *g_ctx = NULL;
static release_fn g_release = NULL;
static ConcordPlatformHost g_host;
static int g_has_host = 0;

int32_t concord_start(void (*on_thread_start)(void *), void *context) {
    (void)on_thread_start;
    (void)context;
    return 0;
}

int32_t concord_set_platform_host(const ConcordPlatformHost *host) {
    if (g_has_host && g_host.release != NULL) {
        g_host.release(g_host.context);
    }
    if (host == NULL) {
        memset(&g_host, 0, sizeof(g_host));
        g_has_host = 0;
        return 0;
    }
    g_host = *host;
    g_has_host = 1;
    // Exercise callbacks immediately to verify cgo callback marshalling.
    if (g_host.protect != NULL) {
        g_host.protect(g_host.context, 42);
    }
    if (g_host.resolve_uid != NULL) {
        int32_t uid = g_host.resolve_uid(g_host.context, 6, "127.0.0.1:1234", "1.1.1.1:443");
        if (uid >= 0 && g_host.resolve_package != NULL) {
            uint8_t buf[128];
            g_host.resolve_package(g_host.context, uid, buf, sizeof(buf));
        }
    }
    return 0;
}

uint64_t concord_open_callback(deliver_fn deliver, void *context, release_fn release) {
    g_deliver = deliver;
    g_ctx = context;
    g_release = release;
    return 1;
}

int32_t concord_send(uint64_t session, const uint8_t *data, size_t len) {
    (void)session;
    if (data == NULL || len == 0 || g_deliver == NULL) {
        return 0;
    }
    const char *reply = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocol\":1,\"server\":{\"implementation\":\"concord\",\"version\":\"0.1.1\",\"build\":\"shim\"}}}";
    if (!g_deliver(g_ctx, (const uint8_t *)reply, strlen(reply))) {
        return 0;
    }
    return 1;
}

void concord_close(uint64_t session) {
    (void)session;
    if (g_release != NULL) {
        release_fn rel = g_release;
        void *ctx = g_ctx;
        g_deliver = NULL;
        g_ctx = NULL;
        g_release = NULL;
        rel(ctx);
    }
}

uint64_t concord_adopt_fd(int32_t fd) {
    if (fd < 0) {
        return 0;
    }
    return (uint64_t)fd + 1000;
}
`

func buildTestConcordShim(t *testing.T) string {
	t.Helper()
	cc := os.Getenv("CC")
	if cc == "" {
		cc = "cc"
	}
	if _, err := exec.LookPath(cc); err != nil {
		t.Skipf("C compiler %q not available: %v", cc, err)
	}
	dir := t.TempDir()
	srcPath := filepath.Join(dir, "shim.c")
	soPath := filepath.Join(dir, "libconcord_shim.so")
	if err := os.WriteFile(srcPath, []byte(testConcordShimSource), 0o600); err != nil {
		t.Fatalf("write shim source: %v", err)
	}
	cmd := exec.Command(cc, "-shared", "-fPIC", "-O2", "-o", soPath, srcPath)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("compile shim shared library failed: %v\n%s", err, string(out))
	}
	return soPath
}

// Regression test for the Android API 29 crash:
// "panic: runtime error: argument of cgo function has Go pointer to unpinned Go pointer"
// when passing a field of the package-global sharedCgoConcordDriver (.data/.bss) to C.
func TestSharedCgoConcordDriverNoGoPointerPanic(t *testing.T) {
	soPath := buildTestConcordShim(t)
	t.Setenv("CONCORD_LIB_PATH", soPath)

	// Reset the package-global driver before and after so the test exercises the exact
	// global sharedCgoConcordDriver instance used in production.
	sharedCgoConcordDriver.unloadForTest()
	t.Cleanup(func() {
		_ = sharedCgoConcordDriver.SetPlatformHost(nil)
		sharedCgoConcordDriver.unloadForTest()
	})

	driver := defaultConcordDriver()

	var protectCalled atomic.Int32
	var resolveUIDCalled atomic.Int32
	var resolvePkgCalled atomic.Int32

	if err := driver.Start(); err != nil {
		t.Fatalf("driver.Start failed: %v", err)
	}
	if err := driver.SetPlatformHost(&concordPlatformCallbacks{
		Protect: func(fd int) bool {
			protectCalled.Store(int32(fd))
			return true
		},
		ResolveUID: func(protocol int, source, target string) int {
			resolveUIDCalled.Store(int32(protocol))
			return 10042
		},
		ResolvePackage: func(uid int) string {
			resolvePkgCalled.Store(int32(uid))
			return "com.makriq.flclash"
		},
	}); err != nil {
		t.Fatalf("driver.SetPlatformHost failed: %v", err)
	}
	if protectCalled.Load() != 42 {
		t.Fatalf("expected protect callback with fd=42, got %d", protectCalled.Load())
	}
	if resolveUIDCalled.Load() != 6 {
		t.Fatalf("expected resolve_uid callback with protocol=6, got %d", resolveUIDCalled.Load())
	}
	if resolvePkgCalled.Load() != 10042 {
		t.Fatalf("expected resolve_package callback with uid=10042, got %d", resolvePkgCalled.Load())
	}

	rpc, err := openConcordRPC(driver)
	if err != nil {
		t.Fatalf("openConcordRPC failed: %v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	var hello concordHelloResult
	if err := rpc.Call(ctx, "core.hello", map[string]any{
		"protocol": map[string]uint32{"min": 1, "max": 1},
		"client":   map[string]string{"name": "flclashm", "version": "1"},
	}, &hello); err != nil {
		rpc.Close()
		t.Fatalf("core.hello via cgo driver failed: %v", err)
	}
	if hello.Protocol != 1 || hello.Server.Implementation != "concord" {
		rpc.Close()
		t.Fatalf("unexpected hello reply: %+v", hello)
	}

	handle, err := driver.AdoptFD(7)
	if err != nil || handle != 1007 {
		rpc.Close()
		t.Fatalf("AdoptFD(7) = (%d, %v), want (1007, nil)", handle, err)
	}

	rpc.Close()
	if err := driver.SetPlatformHost(nil); err != nil {
		t.Fatalf("clear platform host failed: %v", err)
	}
}

// Optional live integration test against a real host-built libconcord.so.
// Set CONCORD_LIVE_LIB_PATH=/path/to/libconcord.so to run against real Concord.
func TestRealConcordLibraryOverCgo(t *testing.T) {
	livePath := os.Getenv("CONCORD_LIVE_LIB_PATH")
	if livePath == "" {
		t.Skip("CONCORD_LIVE_LIB_PATH not set")
	}
	t.Setenv("CONCORD_LIB_PATH", livePath)
	sharedCgoConcordDriver.unloadForTest()
	t.Cleanup(func() {
		engine.Close()
		_ = sharedCgoConcordDriver.SetPlatformHost(nil)
		sharedCgoConcordDriver.unloadForTest()
	})

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	homeDir := t.TempDir()
	if err := engine.Init(ctx, homeDir, 35); err != nil {
		t.Fatalf("engine.Init against real libconcord.so failed: %v", err)
	}
	defer engine.Close()

	if err := engine.SetPlatformHost(&concordPlatformCallbacks{
		Protect:        func(fd int) bool { return true },
		ResolveUID:     func(protocol int, source, target string) int { return -1 },
		ResolvePackage: func(uid int) string { return "" },
	}); err != nil {
		t.Fatalf("engine.SetPlatformHost failed: %v", err)
	}

	raw := defaultRawConfigMap()
	raw["mixed-port"] = 0
	if err := engine.ApplyConfig(ctx, raw, nil, "https://www.gstatic.com/generate_204"); err != nil {
		t.Fatalf("engine.ApplyConfig against real libconcord.so failed: %v", err)
	}
	if err := engine.StartEngine(ctx); err != nil {
		t.Fatalf("engine.StartEngine against real libconcord.so failed: %v", err)
	}
	if _, err := engine.General(ctx); err != nil {
		t.Fatalf("engine.General against real libconcord.so failed: %v", err)
	}
	groups, err := engine.ProxyGroups(ctx)
	if err != nil {
		t.Fatalf("engine.ProxyGroups against real libconcord.so failed: %v", err)
	}
	if len(groups.Groups) == 0 && len(groups.Nodes) == 0 {
		t.Fatalf("expected non-empty proxy groups/nodes from real Concord")
	}
	if _, err := engine.ProxyStates(ctx, nil); err != nil {
		t.Fatalf("engine.ProxyStates against real libconcord.so failed: %v", err)
	}
	if err := engine.SelectProxy(ctx, "GLOBAL", "DIRECT"); err != nil {
		t.Fatalf("engine.SelectProxy against real libconcord.so failed: %v", err)
	}
	if err := engine.PatchConfig(ctx, map[string]any{"mode": "rule"}); err != nil {
		t.Fatalf("engine.PatchConfig against real libconcord.so failed: %v", err)
	}
	if _, err := engine.Providers(ctx); err != nil {
		t.Fatalf("engine.Providers against real libconcord.so failed: %v", err)
	}
	if _, err := engine.Rules(ctx); err != nil {
		t.Fatalf("engine.Rules against real libconcord.so failed: %v", err)
	}
	if _, err := engine.Stats(ctx); err != nil {
		t.Fatalf("engine.Stats against real libconcord.so failed: %v", err)
	}
	if err := engine.ClearDNSCache(ctx); err != nil {
		t.Fatalf("engine.ClearDNSCache against real libconcord.so failed: %v", err)
	}
	if err := engine.ResetTraffic(ctx); err != nil {
		t.Fatalf("engine.ResetTraffic against real libconcord.so failed: %v", err)
	}
	if err := engine.StopEngine(ctx); err != nil {
		t.Fatalf("engine.StopEngine against real libconcord.so failed: %v", err)
	}
}

func TestCgoDriverOptionalSymbolsDoNotLeakHandlesOrFDs(t *testing.T) {
	cc := os.Getenv("CC")
	if cc == "" {
		cc = "cc"
	}
	if _, err := exec.LookPath(cc); err != nil {
		t.Skipf("C compiler %q not available: %v", cc, err)
	}
	const minimalShim = `
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
int32_t concord_start(void (*cb)(void *), void *ctx) { (void)cb; (void)ctx; return 0; }
uint64_t concord_open_callback(bool (*d)(void *, const uint8_t *, size_t), void *c, void (*r)(void *)) {
    (void)d; if (r) r(c); return 0;
}
int32_t concord_send(uint64_t s, const uint8_t *d, size_t l) { (void)s; (void)d; (void)l; return 0; }
void concord_close(uint64_t s) { (void)s; }
`
	dir := t.TempDir()
	srcPath := filepath.Join(dir, "minimal.c")
	soPath := filepath.Join(dir, "libconcord_minimal.so")
	if err := os.WriteFile(srcPath, []byte(minimalShim), 0o600); err != nil {
		t.Fatal(err)
	}
	if out, err := exec.Command(cc, "-shared", "-fPIC", "-O2", "-o", soPath, srcPath).CombinedOutput(); err != nil {
		t.Fatalf("compile minimal shim: %v\n%s", err, string(out))
	}

	t.Setenv("CONCORD_LIB_PATH", soPath)
	sharedCgoConcordDriver.unloadForTest()
	t.Cleanup(func() { sharedCgoConcordDriver.unloadForTest() })

	concordHostsMu.RLock()
	beforeHosts := len(concordHosts)
	concordHostsMu.RUnlock()

	if err := sharedCgoConcordDriver.SetPlatformHost(&concordPlatformCallbacks{
		Protect: func(int) bool { return true },
	}); err != nil {
		t.Fatalf("SetPlatformHost with optional symbol absent failed: %v", err)
	}
	concordHostsMu.RLock()
	afterHosts := len(concordHosts)
	concordHostsMu.RUnlock()
	if afterHosts != beforeHosts {
		t.Fatalf("concordHosts leaked entry when concord_set_platform_host is absent: before=%d after=%d", beforeHosts, afterHosts)
	}

	var fds [2]int
	if err := syscall.Pipe(fds[:]); err != nil {
		t.Fatal(err)
	}
	defer syscall.Close(fds[0])
	if _, err := sharedCgoConcordDriver.AdoptFD(fds[1]); err == nil {
		t.Fatal("expected AdoptFD to fail when concord_adopt_fd symbol is absent")
	}
	// fds[1] must have been closed by AdoptFD on early failure, so reading fds[0] sees EOF.
	var buf [1]byte
	if n, err := syscall.Read(fds[0], buf[:]); n != 0 || err != nil {
		t.Fatalf("expected pipe write end to be closed by AdoptFD, got n=%d err=%v", n, err)
	}
}
