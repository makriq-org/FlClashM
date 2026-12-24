package main

import (
	"testing"
	"time"
)

func TestHTTPStatusRejectionIsNotReportedAsTimeout(t *testing.T) {
	ts := int64(1700000000123)
	generic := []concordDelayRecord{{Time: ts, Delay: 42}}
	rejected := concordDelayRecord{Time: ts, Delay: 0}
	if got := healthCheckDelayValue(rejected, generic); got != -2 {
		t.Fatalf("received HTTP response rejected by expected-status reported as %d, want -2", got)
	}

	okRecord := concordDelayRecord{Time: ts + 1000, Delay: 35}
	if got := healthCheckDelayValue(okRecord, generic); got != 35 {
		t.Fatalf("healthy delay reported as %d, want 35", got)
	}

	// An unrelated successful probe at a different timestamp must not disguise a timeout.
	unrelatedTimeout := concordDelayRecord{Time: ts + 5000, Delay: 0}
	if got := healthCheckDelayValue(unrelatedTimeout, generic); got != -1 {
		t.Fatalf("network timeout reported as %d, want -1", got)
	}
}

func TestHealthCheckDeliveryDoesNotWaitForProbeInterval(t *testing.T) {
	for _, interval := range []time.Duration{time.Second, 100 * time.Second, 300 * time.Second} {
		if got := healthCheckForwardInterval(interval, true, true); got > time.Second || got >= interval {
			t.Fatalf("foreground results wait %s for probe interval %s", got, interval)
		}
		if got := healthCheckForwardInterval(interval, false, true); got >= interval {
			t.Fatalf("lazy providers go untouched for %s, interval %s", got, interval)
		}
	}
	if got := healthCheckForwardInterval(time.Second, false, false); got != backgroundHealthCheckInterval {
		t.Fatal("idle presentation retained foreground polling", got)
	}
}

func TestProviderIntervalIsIncludedOnlyForActiveChecks(t *testing.T) {
	previous := minHealthCheckInterval
	t.Cleanup(func() { minHealthCheckInterval = previous })
	for _, test := range []struct {
		name, check string
		want        time.Duration
	}{
		{"enabled", "{enable: true, url: 'https://example.test/check', interval: 5}", 5 * time.Second},
		{"disabled", "{enable: false, url: 'https://example.test/check', interval: 1}", 100 * time.Second},
		{"not enabled", "{url: 'https://example.test/check', interval: 1}", 100 * time.Second},
		{"empty URL", "{enable: true, url: '', interval: 1}", 100 * time.Second},
		{"blank URL", "{enable: true, url: '  ', interval: 1}", 100 * time.Second},
	} {
		t.Run(test.name, func(t *testing.T) {
			raw, err := parseYAMLConfigBytes([]byte("proxy-groups: [{name: Auto, type: fallback, interval: 100}]\nproxy-providers: {nodes: {health-check: " + test.check + "}}"))
			if err != nil {
				t.Fatal(err)
			}
			computeMinHealthCheckInterval(raw)
			if minHealthCheckInterval != test.want {
				t.Fatalf("touch interval = %v, want %v", minHealthCheckInterval, test.want)
			}
		})
	}
}
