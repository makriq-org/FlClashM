package main

import (
	"core/backend"
	"encoding/json"
	"strings"
	"sync/atomic"
	"testing"

	controlhttp "github.com/metacubex/http"
	"github.com/metacubex/http/httptest"
	"github.com/metacubex/mihomo/hub/route"
)

func TestBackendActionPreservesJSONParams(t *testing.T) {
	var action Action
	if err := json.Unmarshal([]byte(`{"id":"native","method":"backend","data":{"apiVersion":1,"operationId":"native","method":"settings.patch","params":{"patch":{"unknown":9007199254740993}}}}`), &action); err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(action.Data)
	if err != nil {
		t.Fatal(err)
	}
	var request backend.Request
	if err = json.Unmarshal(raw, &request); err != nil {
		t.Fatal(err)
	}
	if string(request.Input) != `{"patch":{"unknown":9007199254740993}}` {
		t.Fatalf("native bridge changed params: %s", request.Input)
	}
}

func TestBackendHostIdentity(t *testing.T) {
	for _, test := range []struct {
		home, packageName string
		allowed           bool
	}{
		{"/data/user/0/com.makriq.flclash/files", "com.makriq.flclash", true},
		{"/data/user/0/com.makriq.flclash.dev/files", "com.makriq.flclash.dev", true},
		{"/data/user/0/com.makriq.flclash.backendtest/files", "com.makriq.flclash.backendtest", true},
		{"/data/user/0/com.makriq.flclash.backendcheck/files", "com.makriq.flclash.backendcheck", true},
		{"/data/user/0/com.makriq.flclash.rust/files", "com.makriq.flclash.rust", true},
		{"/data/user/0/com.makriq.flclash.rust.dev/files", "com.makriq.flclash.rust.dev", true},
		{"/data/user/0/com.makriq.flclash.rust.backendtest/files", "com.makriq.flclash.rust.backendtest", true},
		{"/data/user/0/com.makriq.flclash.rust.backendcheck/files", "com.makriq.flclash.rust.backendcheck", true},
		{"relative/files", "com.makriq.flclash", false},
		{"relative/files", "com.makriq.flclash.rust.dev", false},
		{"", "com.makriq.flclash.dev", false},
		{"/private/files", "com.makriq.flclash.other", false},
		{"/private/files", "com.makriq.flclash.dev.dev", false},
		{"/private/files", "com.makriq.flclash.backendtest.dev", false},
		{"/private/files", "com.makriq.flclash.rust.other", false},
		{"/private/files", "com.makriq.flclash.rust.dev.dev", false},
	} {
		if got := validBackendHost(test.home, test.packageName); got != test.allowed {
			t.Errorf("host %q / %q: allowed=%t, want %t", test.home, test.packageName, got, test.allowed)
		}
	}
}

func TestBackendTestSelfBypass(t *testing.T) {
	expected := strings.Join(allowedBackendPackages, ",")
	for _, pkg := range []string{"com.makriq.flclash.backendtest", "com.makriq.flclash.rust.dev"} {
		packages := backendSelfPackages(pkg)
		if strings.Join(packages, ",") != expected {
			t.Fatalf("package %q self bypass: %v", pkg, packages)
		}
	}
}

func TestAndroidInstallationsHaveDisjointTransportPorts(t *testing.T) {
	seen := map[int]bool{}
	expectedSelf := strings.Join(allowedBackendPackages, ",")
	for _, name := range allowedBackendPackages {
		offset := backendNodePortOffset(name)
		for port := 35000 + offset; port < 37056+offset; port++ {
			if port > 65535 {
				t.Fatalf("installation %q transport port %d exceeds 65535", name, port)
			}
			if seen[port] {
				t.Fatalf("installations share transport port %d", port)
			}
			seen[port] = true
		}
		if strings.Join(backendSelfPackages(name), ",") != expectedSelf {
			t.Fatal("installation can route a sibling transport back into its own VPN", name)
		}
	}
}

func TestControllerAuthenticatesBeforeCommandGate(t *testing.T) {
	var mutations atomic.Int32
	router := route.NewEmbeddedRouter(&route.Config{Secret: "private-token"}, func(next controlhttp.Handler) controlhttp.Handler {
		return controlhttp.HandlerFunc(func(w controlhttp.ResponseWriter, request *controlhttp.Request) {
			if request.Method == "DELETE" {
				mutations.Add(1)
				w.WriteHeader(204)
				return
			}
			next.ServeHTTP(w, request)
		})
	})
	for _, test := range []struct {
		method, path, token string
		status              int
	}{
		{"DELETE", "/connections", "", 401},
		{"DELETE", "/connections", "wrong", 401},
		{"GET", "/version", "", 401},
		{"GET", "/version", "private-token", 200},
		{"DELETE", "/connections", "private-token", 204},
	} {
		request := httptest.NewRequest(test.method, test.path, nil)
		if test.token != "" {
			request.Header.Set("Authorization", "Bearer "+test.token)
		}
		response := httptest.NewRecorder()
		router.ServeHTTP(response, request)
		if response.Code != test.status {
			t.Fatalf("%s %s: %d, want %d", test.method, test.path, response.Code, test.status)
		}
	}
	if mutations.Load() != 1 {
		t.Fatal("unauthenticated mutation reached backend")
	}
}
