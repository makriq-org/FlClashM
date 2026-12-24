package main

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"strconv"
	"strings"
	"time"
)

const defaultSOCKS5HandshakeTimeout = 10 * time.Second

// dialSOCKS5TCP opens a TCP stream through a loopback SOCKS5 inbound (RFC 1928)
// using optional RFC 1929 username/password authentication.
func dialSOCKS5TCP(ctx context.Context, proxyAddr, user, password, targetAddr string) (net.Conn, error) {
	host, portText, err := net.SplitHostPort(targetAddr)
	if err != nil {
		return nil, fmt.Errorf("invalid target address %q: %w", targetAddr, err)
	}
	portNum, err := strconv.Atoi(portText)
	if err != nil || portNum < 1 || portNum > 65535 {
		return nil, fmt.Errorf("invalid target port %q", portText)
	}

	handshakeDeadline := time.Now().Add(defaultSOCKS5HandshakeTimeout)
	if ctxDeadline, ok := ctx.Deadline(); ok && ctxDeadline.Before(handshakeDeadline) {
		handshakeDeadline = ctxDeadline
	}

	dialer := &net.Dialer{Deadline: handshakeDeadline}
	conn, err := dialer.DialContext(ctx, "tcp", proxyAddr)
	if err != nil {
		return nil, err
	}
	_ = conn.SetDeadline(handshakeDeadline)
	stopCancel := context.AfterFunc(ctx, func() {
		_ = conn.Close()
	})
	fail := func(err error) (net.Conn, error) {
		stopCancel()
		_ = conn.Close()
		if ctxErr := ctx.Err(); ctxErr != nil {
			return nil, ctxErr
		}
		return nil, err
	}

	useAuth := user != "" || password != ""
	if useAuth {
		_, err = conn.Write([]byte{0x05, 0x02, 0x00, 0x02})
	} else {
		_, err = conn.Write([]byte{0x05, 0x01, 0x00})
	}
	if err != nil {
		return fail(err)
	}

	var methodReply [2]byte
	if _, err = io.ReadFull(conn, methodReply[:]); err != nil {
		return fail(err)
	}
	if methodReply[0] != 0x05 {
		return fail(errors.New("socks5: invalid protocol version"))
	}
	switch methodReply[1] {
	case 0x00:
		// no auth
	case 0x02:
		if !useAuth || len(user) > 255 || len(password) > 255 {
			return fail(errors.New("socks5: authentication required"))
		}
		authReq := make([]byte, 0, 3+len(user)+len(password))
		authReq = append(authReq, 0x01, byte(len(user)))
		authReq = append(authReq, user...)
		authReq = append(authReq, byte(len(password)))
		authReq = append(authReq, password...)
		if _, err = conn.Write(authReq); err != nil {
			return fail(err)
		}
		var authReply [2]byte
		if _, err = io.ReadFull(conn, authReply[:]); err != nil {
			return fail(err)
		}
		if authReply[1] != 0x00 {
			return fail(errors.New("socks5: authentication rejected"))
		}
	default:
		return fail(fmt.Errorf("socks5: unsupported auth method %d", methodReply[1]))
	}

	req := make([]byte, 0, 7+len(host))
	req = append(req, 0x05, 0x01, 0x00)
	if ip, parseErr := netip.ParseAddr(strings.Trim(host, "[]")); parseErr == nil {
		ip = ip.Unmap()
		if ip.Is4() {
			a4 := ip.As4()
			req = append(req, 0x01)
			req = append(req, a4[:]...)
		} else {
			a16 := ip.As16()
			req = append(req, 0x04)
			req = append(req, a16[:]...)
		}
	} else {
		if len(host) > 255 {
			return fail(errors.New("socks5: host name too long"))
		}
		req = append(req, 0x03, byte(len(host)))
		req = append(req, host...)
	}
	req = binary.BigEndian.AppendUint16(req, uint16(portNum))
	if _, err = conn.Write(req); err != nil {
		return fail(err)
	}

	var head [4]byte
	if _, err = io.ReadFull(conn, head[:]); err != nil {
		return fail(err)
	}
	if head[0] != 0x05 {
		return fail(errors.New("socks5: invalid reply version"))
	}
	if head[1] != 0x00 {
		return fail(fmt.Errorf("socks5: connect failed (code %d)", head[1]))
	}
	var skipLen int
	switch head[3] {
	case 0x01:
		skipLen = 4 + 2
	case 0x04:
		skipLen = 16 + 2
	case 0x03:
		var l [1]byte
		if _, err = io.ReadFull(conn, l[:]); err != nil {
			return fail(err)
		}
		skipLen = int(l[0]) + 2
	default:
		return fail(fmt.Errorf("socks5: invalid reply address type %d", head[3]))
	}
	discard := make([]byte, skipLen)
	if _, err = io.ReadFull(conn, discard); err != nil {
		return fail(err)
	}
	if !stopCancel() {
		_ = conn.Close()
		if ctxErr := ctx.Err(); ctxErr != nil {
			return nil, ctxErr
		}
		return nil, context.Canceled
	}
	_ = conn.SetDeadline(timeZero)
	return conn, nil
}
