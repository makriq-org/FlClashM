package main

import (
	"context"
	"crypto/subtle"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"strconv"
	"sync"
	"time"
)

const (
	socksVersion5       = 0x05
	socksAuthUserPass   = 0x02
	socksAuthNoAccept   = 0xFF
	socksUserPassVer    = 0x01
	socksCmdConnect     = 0x01
	socksAddrIPv4       = 0x01
	socksAddrDomain     = 0x03
	socksAddrIPv6       = 0x04
	socksRepSuccess     = 0x00
	socksRepGeneral     = 0x01
	socksRepHostUnreach = 0x04
	socksRepRefused     = 0x05
	socksRepCmdUnsup    = 0x07
	socksRepAddrUnsup   = 0x08

	handshakeTimeout = 15 * time.Second
	replyTimeout     = 5 * time.Second
	dialTimeout      = 30 * time.Second
)

type dialFunc func(ctx context.Context, network, addr string) (net.Conn, error)

type socks5Server struct {
	username         string
	password         string
	dial             dialFunc
	handshakeTimeout time.Duration
	replyTimeout     time.Duration
	dialTimeout      time.Duration
}

func (s *socks5Server) handshakeWait() time.Duration {
	if s.handshakeTimeout > 0 {
		return s.handshakeTimeout
	}
	return handshakeTimeout
}

func (s *socks5Server) replyWait() time.Duration {
	if s.replyTimeout > 0 {
		return s.replyTimeout
	}
	return replyTimeout
}

func (s *socks5Server) dialWait() time.Duration {
	if s.dialTimeout > 0 {
		return s.dialTimeout
	}
	return dialTimeout
}

func (s *socks5Server) serve(ctx context.Context, ln net.Listener) error {
	serveCtx, cancel := context.WithCancel(ctx)
	var wg sync.WaitGroup
	defer func() {
		cancel()
		_ = ln.Close()
		wg.Wait()
	}()

	stop := context.AfterFunc(serveCtx, func() {
		_ = ln.Close()
	})
	defer stop()

	for {
		conn, err := ln.Accept()
		if err != nil {
			if serveCtx.Err() != nil || errors.Is(err, net.ErrClosed) {
				return nil
			}
			var ne net.Error
			if errors.As(err, &ne) && ne.Timeout() {
				continue
			}
			return err
		}
		wg.Add(1)
		go func(c net.Conn) {
			defer wg.Done()
			s.handle(serveCtx, c)
		}(conn)
	}
}

func (s *socks5Server) handle(ctx context.Context, client net.Conn) {
	defer client.Close()
	stopClose := context.AfterFunc(ctx, func() {
		_ = client.Close()
	})
	defer stopClose()
	_ = client.SetDeadline(time.Now().Add(s.handshakeWait()))

	if err := s.negotiateAuth(client); err != nil {
		return
	}
	target, err := s.readRequest(client)
	if err != nil {
		return
	}
	_ = client.SetDeadline(time.Time{})

	dialCtx, cancel := context.WithTimeout(ctx, s.dialWait())
	remote, err := s.dial(dialCtx, "tcp", target)
	cancel()
	if err != nil {
		_ = client.SetWriteDeadline(time.Now().Add(s.replyWait()))
		_ = writeReply(client, mapDialError(err))
		return
	}
	defer remote.Close()

	_ = client.SetWriteDeadline(time.Now().Add(s.replyWait()))
	if err := writeReply(client, socksRepSuccess); err != nil {
		if dm, ok := remote.(dirtyMarker); ok {
			dm.MarkDirty()
		}
		return
	}
	_ = client.SetWriteDeadline(time.Time{})

	relay(ctx, client, remote)
}

func (s *socks5Server) negotiateAuth(conn net.Conn) error {
	var header [2]byte
	if _, err := io.ReadFull(conn, header[:]); err != nil {
		return err
	}
	if header[0] != socksVersion5 {
		return errors.New("unsupported socks version")
	}
	methods := make([]byte, int(header[1]))
	if _, err := io.ReadFull(conn, methods); err != nil {
		return err
	}
	supportsUserPass := false
	for _, m := range methods {
		if m == socksAuthUserPass {
			supportsUserPass = true
			break
		}
	}
	if !supportsUserPass {
		_, _ = conn.Write([]byte{socksVersion5, socksAuthNoAccept})
		return errors.New("client does not offer username/password auth")
	}
	if _, err := conn.Write([]byte{socksVersion5, socksAuthUserPass}); err != nil {
		return err
	}

	var ver [2]byte
	if _, err := io.ReadFull(conn, ver[:]); err != nil {
		return err
	}
	if ver[0] != socksUserPassVer {
		_, _ = conn.Write([]byte{socksUserPassVer, 0x01})
		return errors.New("unsupported auth subnegotiation version")
	}
	user := make([]byte, int(ver[1]))
	if _, err := io.ReadFull(conn, user); err != nil {
		return err
	}
	var passLen [1]byte
	if _, err := io.ReadFull(conn, passLen[:]); err != nil {
		return err
	}
	pass := make([]byte, int(passLen[0]))
	if _, err := io.ReadFull(conn, pass); err != nil {
		return err
	}

	userOK := subtle.ConstantTimeCompare(user, []byte(s.username)) == 1
	passOK := subtle.ConstantTimeCompare(pass, []byte(s.password)) == 1
	if !userOK || !passOK {
		_, _ = conn.Write([]byte{socksUserPassVer, 0x01})
		return errors.New("invalid credentials")
	}
	_, err := conn.Write([]byte{socksUserPassVer, 0x00})
	return err
}

func (s *socks5Server) readRequest(conn net.Conn) (string, error) {
	var hdr [4]byte
	if _, err := io.ReadFull(conn, hdr[:]); err != nil {
		return "", err
	}
	if hdr[0] != socksVersion5 || hdr[2] != 0x00 {
		_ = writeReply(conn, socksRepGeneral)
		return "", errors.New("invalid socks5 request header")
	}
	if hdr[1] != socksCmdConnect {
		_ = writeReply(conn, socksRepCmdUnsup)
		return "", errors.New("unsupported socks5 command")
	}

	var host string
	switch hdr[3] {
	case socksAddrIPv4:
		var addr [4]byte
		if _, err := io.ReadFull(conn, addr[:]); err != nil {
			return "", err
		}
		host = net.IP(addr[:]).String()
	case socksAddrDomain:
		var length [1]byte
		if _, err := io.ReadFull(conn, length[:]); err != nil {
			return "", err
		}
		if length[0] == 0 {
			_ = writeReply(conn, socksRepAddrUnsup)
			return "", errors.New("empty domain")
		}
		domain := make([]byte, int(length[0]))
		if _, err := io.ReadFull(conn, domain); err != nil {
			return "", err
		}
		host = string(domain)
	case socksAddrIPv6:
		var addr [16]byte
		if _, err := io.ReadFull(conn, addr[:]); err != nil {
			return "", err
		}
		host = net.IP(addr[:]).String()
	default:
		_ = writeReply(conn, socksRepAddrUnsup)
		return "", fmt.Errorf("unsupported address type %d", hdr[3])
	}

	var portBuf [2]byte
	if _, err := io.ReadFull(conn, portBuf[:]); err != nil {
		return "", err
	}
	port := int(binary.BigEndian.Uint16(portBuf[:]))
	if port < 1 || port > 65535 {
		_ = writeReply(conn, socksRepGeneral)
		return "", errors.New("invalid target port")
	}
	return net.JoinHostPort(host, strconv.Itoa(port)), nil
}

func writeReply(conn net.Conn, rep byte) error {
	_, err := conn.Write([]byte{
		socksVersion5,
		rep,
		0x00,
		socksAddrIPv4,
		0, 0, 0, 0,
		0, 0,
	})
	return err
}

func mapDialError(err error) byte {
	var opErr *net.OpError
	if errors.As(err, &opErr) {
		if opErr.Timeout() {
			return socksRepHostUnreach
		}
		return socksRepRefused
	}
	return socksRepGeneral
}

type closeWriter interface {
	CloseWrite() error
}

func relay(ctx context.Context, a, b net.Conn) {
	stop := context.AfterFunc(ctx, func() {
		_ = a.Close()
		_ = b.Close()
	})
	defer stop()

	done := make(chan struct{}, 2)
	copySide := func(dst, src net.Conn) {
		_, err := io.Copy(dst, src)
		if err != nil {
			if dm, ok := a.(dirtyMarker); ok {
				dm.MarkDirty()
			}
			if dm, ok := b.(dirtyMarker); ok {
				dm.MarkDirty()
			}
			_ = a.Close()
			_ = b.Close()
		} else if cw, ok := dst.(closeWriter); ok {
			_ = cw.CloseWrite()
		} else {
			_ = dst.Close()
		}
		done <- struct{}{}
	}
	go copySide(b, a)
	go copySide(a, b)
	<-done
	<-done
}
