package main

import (
	"errors"
	"sync"
)

// concordPlatformCallbacks mirrors ConcordPlatformHost in third_party/concord/bins/android/src/abi.rs.
type concordPlatformCallbacks struct {
	Protect        func(fd int) bool
	ResolveUID     func(protocol int, source, target string) int
	ResolvePackage func(uid int) string
}

// concordSession is a single bidirectional JSON-RPC 2.0 frame session with Concord.
type concordSession interface {
	Send(data []byte) error
	Close()
}

// concordDriver abstracts the native libconcord.so FFI entry points so both
// cgo (real libconcord.so via dlopen) and !cgo / unit tests share one client.
type concordDriver interface {
	Start() error
	SetPlatformHost(host *concordPlatformCallbacks) error
	Open(deliver func(data []byte) bool, release func()) (concordSession, error)
	AdoptFD(fd int) (uint64, error)
}

var (
	errConcordUnavailable = errors.New("concord engine library is unavailable")

	concordDriverMu       sync.RWMutex
	concordDriverOverride concordDriver
)

func activeConcordDriver() concordDriver {
	concordDriverMu.RLock()
	override := concordDriverOverride
	concordDriverMu.RUnlock()
	if override != nil {
		return override
	}
	return defaultConcordDriver()
}

func hasConcordDriverOverride() bool {
	concordDriverMu.RLock()
	override := concordDriverOverride
	concordDriverMu.RUnlock()
	return override != nil
}

// setConcordDriverForTest installs a custom driver for tests and returns a cleanup func.
func setConcordDriverForTest(driver concordDriver) func() {
	concordDriverMu.Lock()
	previous := concordDriverOverride
	concordDriverOverride = driver
	concordDriverMu.Unlock()
	return func() {
		concordDriverMu.Lock()
		concordDriverOverride = previous
		concordDriverMu.Unlock()
	}
}
