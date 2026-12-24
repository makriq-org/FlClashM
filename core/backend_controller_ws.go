package main

import (
	"bufio"
	"context"
	"crypto/sha1"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"
)

const wsAcceptGUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

func isWebSocketRequest(r *http.Request) bool {
	if !strings.EqualFold(r.Header.Get("Upgrade"), "websocket") {
		return false
	}
	for _, value := range r.Header.Values("Connection") {
		for _, part := range strings.Split(value, ",") {
			if strings.EqualFold(strings.TrimSpace(part), "upgrade") {
				return true
			}
		}
	}
	return false
}

type controllerWSConn struct {
	conn    net.Conn
	rw      *bufio.ReadWriter
	writeMu sync.Mutex
	closed  chan struct{}
	once    sync.Once
}

var controllerWSRegistry struct {
	mu    sync.Mutex
	epoch uint64
	conns map[*controllerWSConn]struct{}
}

func controllerWSEpoch() uint64 {
	controllerWSRegistry.mu.Lock()
	epoch := controllerWSRegistry.epoch
	controllerWSRegistry.mu.Unlock()
	return epoch
}

func registerControllerWS(ws *controllerWSConn, expectedEpoch uint64, ctx context.Context) bool {
	controllerWSRegistry.mu.Lock()
	defer controllerWSRegistry.mu.Unlock()
	if controllerWSRegistry.epoch != expectedEpoch || (ctx != nil && ctx.Err() != nil) {
		return false
	}
	if controllerWSRegistry.conns == nil {
		controllerWSRegistry.conns = make(map[*controllerWSConn]struct{})
	}
	controllerWSRegistry.conns[ws] = struct{}{}
	return true
}

func unregisterControllerWS(ws *controllerWSConn) {
	controllerWSRegistry.mu.Lock()
	delete(controllerWSRegistry.conns, ws)
	controllerWSRegistry.mu.Unlock()
}

func closeControllerWebSockets() {
	controllerWSRegistry.mu.Lock()
	controllerWSRegistry.epoch++
	active := make([]*controllerWSConn, 0, len(controllerWSRegistry.conns))
	for ws := range controllerWSRegistry.conns {
		active = append(active, ws)
	}
	controllerWSRegistry.conns = make(map[*controllerWSConn]struct{})
	controllerWSRegistry.mu.Unlock()
	for _, ws := range active {
		ws.Close()
	}
}

func upgradeControllerWebSocket(w http.ResponseWriter, r *http.Request) (*controllerWSConn, error) {
	epoch := controllerWSEpoch()
	if err := r.Context().Err(); err != nil {
		return nil, err
	}
	key := strings.TrimSpace(r.Header.Get("Sec-WebSocket-Key"))
	if key == "" {
		http.Error(w, "missing Sec-WebSocket-Key", http.StatusBadRequest)
		return nil, errors.New("missing Sec-WebSocket-Key")
	}
	hijacker, ok := w.(http.Hijacker)
	if !ok {
		http.Error(w, "websocket hijack unsupported", http.StatusInternalServerError)
		return nil, errors.New("hijack unsupported")
	}
	conn, rw, err := hijacker.Hijack()
	if err != nil {
		return nil, err
	}

	sum := sha1.Sum([]byte(key + wsAcceptGUID))
	accept := base64.StdEncoding.EncodeToString(sum[:])

	response := "HTTP/1.1 101 Switching Protocols\r\n" +
		"Upgrade: websocket\r\n" +
		"Connection: Upgrade\r\n" +
		"Sec-WebSocket-Accept: " + accept + "\r\n\r\n"
	_ = conn.SetWriteDeadline(time.Now().Add(5 * time.Second))
	if _, err := rw.WriteString(response); err != nil {
		_ = conn.Close()
		return nil, err
	}
	if err := rw.Flush(); err != nil {
		_ = conn.Close()
		return nil, err
	}
	_ = conn.SetWriteDeadline(time.Time{})

	ws := &controllerWSConn{
		conn:   conn,
		rw:     rw,
		closed: make(chan struct{}),
	}
	if !registerControllerWS(ws, epoch, r.Context()) {
		ws.Close()
		return nil, net.ErrClosed
	}
	go ws.readLoop()
	return ws, nil
}

func (c *controllerWSConn) closeSignal() <-chan struct{} {
	return c.closed
}

func (c *controllerWSConn) Close() {
	c.once.Do(func() {
		unregisterControllerWS(c)
		close(c.closed)
		_ = c.conn.Close()
	})
}

func (c *controllerWSConn) writeFrame(opcode byte, payload []byte) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	select {
	case <-c.closed:
		return net.ErrClosed
	default:
	}

	var header [10]byte
	header[0] = 0x80 | (opcode & 0x0f)
	n := len(payload)
	headerLen := 2
	switch {
	case n < 126:
		header[1] = byte(n)
	case n <= 0xffff:
		header[1] = 126
		binary.BigEndian.PutUint16(header[2:4], uint16(n))
		headerLen = 4
	default:
		header[1] = 127
		binary.BigEndian.PutUint64(header[2:10], uint64(n))
		headerLen = 10
	}

	_ = c.conn.SetWriteDeadline(time.Now().Add(5 * time.Second))
	if _, err := c.conn.Write(header[:headerLen]); err != nil {
		c.Close()
		return err
	}
	if n > 0 {
		if _, err := c.conn.Write(payload); err != nil {
			c.Close()
			return err
		}
	}
	return nil
}

func (c *controllerWSConn) writeJSON(value any) error {
	payload, err := json.Marshal(value)
	if err != nil {
		return err
	}
	return c.writeFrame(0x1, payload)
}

func (c *controllerWSConn) readLoop() {
	defer c.Close()
	var head [2]byte
	for {
		if _, err := io.ReadFull(c.rw, head[:]); err != nil {
			return
		}
		fin := (head[0] & 0x80) != 0
		opcode := head[0] & 0x0f
		masked := (head[1] & 0x80) != 0
		if !masked {
			// RFC 6455 section 5.1: client-to-server frames MUST be masked.
			_ = c.writeFrame(0x8, nil)
			return
		}
		payloadLen := uint64(head[1] & 0x7f)
		switch payloadLen {
		case 126:
			var ext [2]byte
			if _, err := io.ReadFull(c.rw, ext[:]); err != nil {
				return
			}
			payloadLen = uint64(binary.BigEndian.Uint16(ext[:]))
		case 127:
			var ext [8]byte
			if _, err := io.ReadFull(c.rw, ext[:]); err != nil {
				return
			}
			payloadLen = binary.BigEndian.Uint64(ext[:])
		}
		if payloadLen > 64*1024 {
			return
		}
		if opcode >= 0x8 && (!fin || payloadLen > 125) {
			// RFC 6455 section 5.5: control frames must not be fragmented and <= 125 bytes.
			_ = c.writeFrame(0x8, nil)
			return
		}
		var maskKey [4]byte
		if masked {
			if _, err := io.ReadFull(c.rw, maskKey[:]); err != nil {
				return
			}
		}
		payload := make([]byte, payloadLen)
		if payloadLen > 0 {
			if _, err := io.ReadFull(c.rw, payload); err != nil {
				return
			}
			if masked {
				for i := range payload {
					payload[i] ^= maskKey[i%4]
				}
			}
		}
		switch opcode {
		case 0x8: // close
			_ = c.writeFrame(0x8, nil)
			return
		case 0x9: // ping -> pong
			if err := c.writeFrame(0xA, payload); err != nil {
				return
			}
		}
	}
}

func controllerStreamInterval(r *http.Request) time.Duration {
	raw := strings.TrimSpace(r.URL.Query().Get("interval"))
	if raw == "" {
		return time.Second
	}
	ms, err := strconv.Atoi(raw)
	if err != nil || ms <= 0 {
		return time.Second
	}
	d := time.Duration(ms) * time.Millisecond
	if d < 100*time.Millisecond {
		return 100 * time.Millisecond
	}
	if d > 60*time.Second {
		return 60 * time.Second
	}
	return d
}

func serveControllerPeriodicWS(w http.ResponseWriter, r *http.Request, interval time.Duration, sample func() any) {
	ws, err := upgradeControllerWebSocket(w, r)
	if err != nil {
		return
	}
	defer ws.Close()

	if err := ws.writeJSON(sample()); err != nil {
		return
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case <-ws.closeSignal():
			return
		case <-ticker.C:
			if err := ws.writeJSON(sample()); err != nil {
				return
			}
		}
	}
}

func serveControllerLogs(w http.ResponseWriter, r *http.Request) {
	minLevel := getCoreLogLevel()
	if rawLevel := strings.TrimSpace(r.URL.Query().Get("level")); rawLevel != "" {
		minLevel = parseCoreLogLevel(rawLevel)
	}
	ch, unsubscribe := subscribeCoreLogs(64)
	defer unsubscribe()

	if isWebSocketRequest(r) {
		ws, err := upgradeControllerWebSocket(w, r)
		if err != nil {
			return
		}
		defer ws.Close()
		for {
			select {
			case <-r.Context().Done():
				return
			case <-ws.closeSignal():
				return
			case rec, ok := <-ch:
				if !ok {
					return
				}
				if rec.Level < minLevel {
					continue
				}
				if err := ws.writeJSON(map[string]string{
					"type":    rec.Level.String(),
					"payload": rec.Payload,
				}); err != nil {
					return
				}
			}
		}
	}

	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.WriteHeader(http.StatusOK)
	flusher, _ := w.(http.Flusher)
	if flusher != nil {
		flusher.Flush()
	}
	enc := json.NewEncoder(w)
	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	for {
		select {
		case <-ctx.Done():
			return
		case rec := <-ch:
			if rec.Level < minLevel {
				continue
			}
			if err := enc.Encode(map[string]string{
				"type":    rec.Level.String(),
				"payload": rec.Payload,
			}); err != nil {
				return
			}
			if flusher != nil {
				flusher.Flush()
			}
		}
	}
}
