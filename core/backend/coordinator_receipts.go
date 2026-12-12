package backend

import (
	"context"
	"errors"
	"regexp"
	"strings"
	"unicode"
)

const maxReceipts = 128

// Autonomous receipts (OS recovery/revocation, reserve wake/sleep) share the
// history but may occupy only a few slots, so a persistently retried system
// operation cannot evict the outcome of a user command.
const maxSystemReceipts = 16

func systemReceipt(id string) bool {
	return strings.HasPrefix(id, "system-") || strings.HasPrefix(id, "node-")
}

func appendReceipt(receipts []Receipt, receipt Receipt) []Receipt {
	for i := range receipts {
		if receipts[i].OperationID == receipt.OperationID {
			receipts[i] = receipt
			return receipts
		}
	}
	receipts = append(receipts, receipt)
	if systemReceipt(receipt.OperationID) {
		count := 0
		for _, existing := range receipts {
			if systemReceipt(existing.OperationID) {
				count++
			}
		}
		for i := 0; count > maxSystemReceipts && i < len(receipts); {
			if systemReceipt(receipts[i].OperationID) {
				receipts = append(receipts[:i], receipts[i+1:]...)
				count--
				continue
			}
			i++
		}
	}
	if len(receipts) > maxReceipts {
		receipts = receipts[len(receipts)-maxReceipts:]
	}
	return receipts
}

const maxReceiptError = 300

var (
	receiptURLCredentials = regexp.MustCompile(`([A-Za-z][A-Za-z0-9+.-]*://)[^/\s@]+@`)
	receiptSecretValues   = regexp.MustCompile(`(?i)(password|passwd|secret|token|uuid|private[-_]?key|pre-shared-key|psk|auth[a-z_-]*)(["']?\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s,;}\]]+)`)
)

// failureLocked classifies a failed execution for its receipt. Caller holds mu.
func (c *runtimeCoordinator) failureLocked(e *execution, err error) (status, code, message string) {
	switch {
	case c.closed || errors.Is(err, ErrClosed):
		code, message = ErrorCodeClosed, "backend closed"
	case c.epoch != e.epoch:
		code, message = ErrorCodeSuperseded, "operation superseded by a newer command"
	case e.ctx.Err() != nil || errors.Is(err, context.Canceled):
		code, message = ErrorCodeCancelled, "operation cancelled"
	case errors.Is(err, ErrSuperseded):
		code, message = ErrorCodeSuperseded, "operation superseded by a newer command"
	default:
		return "failed", ErrorCode(err), describeError(err)
	}
	return "cancelled", code, message
}

// ErrorCode maps an API rejection to a stable receipt error code.
func ErrorCode(err error) string {
	switch {
	case err == nil:
		return ""
	case errors.Is(err, ErrClosed):
		return ErrorCodeClosed
	case errors.Is(err, ErrSuperseded):
		return ErrorCodeSuperseded
	case errors.Is(err, context.Canceled):
		return ErrorCodeCancelled
	}
	var failure *Failure
	if errors.As(err, &failure) {
		return failure.Code
	}
	if errors.Is(err, context.DeadlineExceeded) {
		return "timeout"
	}
	return ErrorCodeFailed
}

// describeError returns the first meaningful line of an error chain as short
// user-facing text. Joined rollback errors and cancellation markers follow the
// root cause; credentials embedded in URLs or key/value pairs are redacted.
// Full errors still reach the host's redacting RuntimeDiagnostics sink.
func describeError(err error) string {
	message := ""
	for _, line := range strings.Split(err.Error(), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || line == context.Canceled.Error() || line == ErrSuperseded.Error() || line == ErrClosed.Error() {
			continue
		}
		message = line
		break
	}
	if message == "" {
		return "operation failed"
	}
	message = receiptURLCredentials.ReplaceAllString(message, "${1}***@")
	message = receiptSecretValues.ReplaceAllString(message, "${1}${2}***")
	message = strings.Map(func(r rune) rune {
		if unicode.IsControl(r) {
			return ' '
		}
		return r
	}, message)
	if runes := []rune(message); len(runes) > maxReceiptError {
		message = string(runes[:maxReceiptError-1]) + "…"
	}
	return message
}
