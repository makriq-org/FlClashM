//go:build android && cgo

package main

import "sync"

var diagnosticLogOnce sync.Once

func startDiagnosticLog() {
	diagnosticLogOnce.Do(func() {
		logEmitStderr.Store(true)
	})
}
