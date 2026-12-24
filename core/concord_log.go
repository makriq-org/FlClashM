package main

import (
	"fmt"
	"os"
	"strings"
	"sync"
	"sync/atomic"
)

type coreLogLevel int

const (
	coreLogDebug coreLogLevel = iota
	coreLogInfo
	coreLogWarning
	coreLogError
	coreLogSilent
)

func parseCoreLogLevel(name string) coreLogLevel {
	switch strings.ToLower(strings.TrimSpace(name)) {
	case "debug":
		return coreLogDebug
	case "info":
		return coreLogInfo
	case "warning", "warn":
		return coreLogWarning
	case "error":
		return coreLogError
	case "silent":
		return coreLogSilent
	default:
		return coreLogInfo
	}
}

func (l coreLogLevel) String() string {
	switch l {
	case coreLogDebug:
		return "debug"
	case coreLogInfo:
		return "info"
	case coreLogWarning:
		return "warning"
	case coreLogError:
		return "error"
	case coreLogSilent:
		return "silent"
	default:
		return "info"
	}
}

type coreLogEvent struct {
	LogLevel string `json:"LogLevel"`
	Payload  string `json:"Payload"`
}

var (
	currentLogLevel atomic.Int32
	logDispatchMu   sync.RWMutex
	logEmitToUI     atomic.Bool
	logEmitStderr   atomic.Bool
)

func init() {
	currentLogLevel.Store(int32(coreLogInfo))
}

func setCoreLogLevel(level coreLogLevel) {
	currentLogLevel.Store(int32(level))
}

func getCoreLogLevel() coreLogLevel {
	return coreLogLevel(currentLogLevel.Load())
}

func emitCoreLog(level coreLogLevel, payload string) {
	if strings.Contains(payload, "http: Server closed") {
		return
	}
	if logEmitStderr.Load() {
		alwaysKeep := level >= coreLogWarning && level < coreLogSilent
		if level >= getCoreLogLevel() || alwaysKeep {
			_, _ = fmt.Fprintf(os.Stderr, "[concord][%s] %s\n", level.String(), payload)
		}
	}
	if level < getCoreLogLevel() {
		return
	}
	if logEmitToUI.Load() && uiActive.Load() {
		sendMessage(Message{
			Type: LogMessage,
			Data: coreLogEvent{
				LogLevel: level.String(),
				Payload:  payload,
			},
		})
	}
}

func coreLogDebugf(format string, args ...any) {
	emitCoreLog(coreLogDebug, fmt.Sprintf(format, args...))
}

func coreLogInfof(format string, args ...any) {
	emitCoreLog(coreLogInfo, fmt.Sprintf(format, args...))
}

func coreLogWarnf(format string, args ...any) {
	emitCoreLog(coreLogWarning, fmt.Sprintf(format, args...))
}

func coreLogErrorf(format string, args ...any) {
	emitCoreLog(coreLogError, fmt.Sprintf(format, args...))
}
