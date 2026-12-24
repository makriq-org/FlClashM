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

type coreLogStreamRecord struct {
	Level   coreLogLevel
	Payload string
}

var (
	currentLogLevel atomic.Int32
	logDispatchMu   sync.RWMutex
	logNextSubID    uint64
	logSubscribers  = map[uint64]chan coreLogStreamRecord{}
	logEmitToUI     atomic.Bool
	logEmitStderr   atomic.Bool
)

func subscribeCoreLogs(bufSize int) (<-chan coreLogStreamRecord, func()) {
	if bufSize <= 0 {
		bufSize = 64
	}
	ch := make(chan coreLogStreamRecord, bufSize)
	logDispatchMu.Lock()
	logNextSubID++
	id := logNextSubID
	logSubscribers[id] = ch
	logDispatchMu.Unlock()
	return ch, func() {
		logDispatchMu.Lock()
		delete(logSubscribers, id)
		logDispatchMu.Unlock()
	}
}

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
	logDispatchMu.RLock()
	for _, ch := range logSubscribers {
		select {
		case ch <- coreLogStreamRecord{Level: level, Payload: payload}:
		default:
		}
	}
	logDispatchMu.RUnlock()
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
