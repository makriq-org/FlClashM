package isolation

import (
	"sync"
	"sync/atomic"
)

// PacketQueue keeps potentially blocking UID lookups off the packet reader.
// The reader only submits work. One worker per shard preserves order on a
// socket, and a full shard rejects additional packets without blocking.
type PacketQueue struct {
	mu     sync.Mutex
	closed atomic.Bool
	shards [2]chan func(bool)
}

func NewPacketQueue() *PacketQueue {
	queue := &PacketQueue{}
	for i := range queue.shards {
		shard := make(chan func(bool), 128)
		queue.shards[i] = shard
		go func() {
			for packet := range shard {
				packet(!queue.closed.Load())
			}
		}()
	}
	return queue
}

func (q *PacketQueue) Submit(port uint16, packet func(bool)) bool {
	q.mu.Lock()
	defer q.mu.Unlock()
	if q.closed.Load() {
		return false
	}
	select {
	case q.shards[int(port)%len(q.shards)] <- packet:
		return true
	default:
		return false
	}
}

// Close releases queued packets even if a worker is stuck in a platform call.
func (q *PacketQueue) Close() {
	q.mu.Lock()
	if q.closed.Swap(true) {
		q.mu.Unlock()
		return
	}
	for _, shard := range q.shards {
		close(shard)
	}
	q.mu.Unlock()
	for _, shard := range q.shards {
		for packet := range shard {
			packet(false)
		}
	}
}
