package isolation

import (
	"testing"
	"time"
)

func TestPacketQueueDropsWhenFullAndDrainsWhileWorkerIsBlocked(t *testing.T) {
	queue := NewPacketQueue()
	started := make(chan struct{})
	unblock := make(chan struct{})
	defer close(unblock)
	defer queue.Close()
	if !queue.Submit(2, func(bool) {
		close(started)
		<-unblock
	}) {
		t.Fatal("first packet was rejected")
	}
	select {
	case <-started:
	case <-time.After(time.Second):
		t.Fatal("packet worker did not start")
	}
	count := 0
	for queue.Submit(2, func(open bool) {
		if open {
			t.Error("queued packet survived shutdown")
		}
		count--
	}) {
		count++
	}
	if count != cap(queue.shards[0]) {
		t.Fatalf("queued %d packets", count)
	}
	queue.Close()
	if count != 0 || queue.Submit(2, func(bool) {}) {
		t.Fatal("queue accepted or retained packets after shutdown")
	}
}
