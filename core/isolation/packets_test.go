package isolation

import (
	"sync"
	"sync/atomic"
	"testing"
)

func TestPacketQueueDropsOnOverflowAndReleasesOnClose(t *testing.T) {
	queue := NewPacketQueue()
	block := make(chan struct{})
	started := make(chan struct{})
	var dropped atomic.Int64
	var wg sync.WaitGroup

	// Block shard 0 with one worker job.
	wg.Add(1)
	if !queue.Submit(0, func(open bool) {
		close(started)
		<-block
		wg.Done()
	}) {
		t.Fatal("initial submit failed")
	}
	<-started

	// Fill shard 0 completely (128 buffered entries) and confirm overflow returns false.
	for range 128 {
		wg.Add(1)
		if !queue.Submit(0, func(open bool) {
			if !open {
				dropped.Add(1)
			}
			wg.Done()
		}) {
			t.Fatal("expected shard capacity 128 to accept item")
		}
	}
	if queue.Submit(0, func(bool) {}) {
		t.Fatal("full shard must reject excess packets without blocking")
	}

	// Close must drain all 128 queued items with open=false even while worker is blocked.
	queue.Close()
	if dropped.Load() != 128 {
		t.Fatalf("dropped = %d, want 128", dropped.Load())
	}
	if queue.Submit(0, func(bool) {}) {
		t.Fatal("closed queue must reject submissions")
	}

	close(block)
	wg.Wait()
}
