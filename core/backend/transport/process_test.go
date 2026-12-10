package transport

import (
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/netip"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"core/backend"
	"core/backend/compile"
)

func TestMain(m *testing.M) {
	if os.Getenv("FLCLASHM_TRANSPORT_HELPER") == "1" {
		if mode := os.Getenv("FLCLASHM_TRANSPORT_SHUTDOWN"); mode != "" {
			signals := make(chan os.Signal, 1)
			signal.Notify(signals, os.Interrupt)
			_ = os.WriteFile("ready", nil, 0600)
			for range signals {
				_ = os.WriteFile("interrupt-received", nil, 0600)
				if mode == "graceful" {
					_ = os.WriteFile("left-room", nil, 0600)
					os.Exit(0)
				}
			}
		}
		if os.Getenv("FLCLASHM_TRANSPORT_FAIL") == "1" {
			fmt.Fprintln(os.Stdout, "helper stdout")
			fmt.Fprint(os.Stderr, "configuration rejected")
			os.Exit(23)
		}
		if len(os.Args) > 3 && os.Args[1] == "--backend-parent" {
			executable, _ := os.Executable()
			port, _ := strconv.Atoi(os.Args[3])
			node := backend.NodePlan{
				ID: "byedpi-" + strings.Repeat("c", 32), Type: "byedpi", Host: "127.0.0.1", Port: port,
				Metadata: map[string]string{"service-auth-user": "user", "service-auth-password": "password"},
			}
			adapter := &ProcessAdapter{Home: os.Args[2], ABI: "host", Executables: map[string]string{"byedpi": executable}}
			if err := adapter.Start(context.Background(), backend.NodeLaunch{Node: node, Strategy: "-d1"}); err != nil {
				os.Exit(5)
			}
			_, _ = fmt.Fprintln(os.Stdout, "started")
			_, _ = os.Stdin.Read(make([]byte, 1))
			os.Exit(0)
		}

		raw, _ := json.Marshal(os.Args[1:])
		_ = os.WriteFile(".argv.json", raw, 0600)
		port := ""
		for i, arg := range os.Args {
			if arg == "--port" && i+1 < len(os.Args) {
				port = os.Args[i+1]
			}
		}
		if port == "" {
			// qwdtt получает порт только в конфигурационном файле.
			for i, arg := range os.Args {
				if arg == "-config" && i+1 < len(os.Args) {
					var cfg struct {
						Socks struct {
							Listen string `json:"listen"`
						} `json:"socks"`
					}
					if raw, err := os.ReadFile(os.Args[i+1]); err == nil && json.Unmarshal(raw, &cfg) == nil {
						if _, p, err := net.SplitHostPort(cfg.Socks.Listen); err == nil {
							port = p
						}
					}
				}
			}
		}
		if port == "" {
			os.Exit(4)
		}
		listener, err := net.Listen("tcp", "127.0.0.1:"+port)
		if err != nil {
			os.Exit(2)
		}
		for {
			connection, err := listener.Accept()
			if err != nil {
				os.Exit(3)
			}
			_ = connection.Close()
		}
	}
	os.Exit(m.Run())
}

func TestProcessDiagnosticsCaptureBothStreamsAndExitStatus(t *testing.T) {
	t.Setenv("FLCLASHM_TRANSPORT_HELPER", "1")
	t.Setenv("FLCLASHM_TRANSPORT_FAIL", "1")
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	lines := make(chan string, 8)
	adapter := &ProcessAdapter{Home: t.TempDir(), ABI: "host", Executables: map[string]string{"byedpi": executable}, Log: func(kind, line string) {
		if kind != "byedpi" {
			t.Errorf("unexpected source: %s", kind)
		}
		lines <- line
	}}
	defer adapter.StopAll(context.Background())
	port, err := adapter.AllocatePort(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	node := testNode(t, "byedpi", port)
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	if err = adapter.Start(context.Background(), backend.NodeLaunch{Node: node}); err != nil {
		t.Fatal(err)
	}
	var output []string
	deadline := time.After(5 * time.Second)
	for {
		select {
		case line := <-lines:
			output = append(output, line)
			if line == "process exited: exit status 23" {
				text := strings.Join(output, "\n")
				if !strings.Contains(text, "helper stdout") || !strings.Contains(text, "configuration rejected") {
					t.Fatalf("lost child output: %q", text)
				}
				// The exit diagnostic may be delivered just before done closes.
				adapter.mu.Lock()
				done := adapter.processes[node.ID].done
				adapter.mu.Unlock()
				<-done
				observation, err := adapter.Observe(context.Background(), node.ID)
				if err != nil || observation.State != "degraded" || !strings.Contains(observation.Message, "exit status 23") {
					t.Fatal("exit status missing from observation", observation, err)
				}
				return
			}
		case <-deadline:
			t.Fatalf("missing child diagnostics: %q", output)
		}
	}
}

func TestProcessCannotBorrowAnExistingListener(t *testing.T) {
	t.Setenv("FLCLASHM_TRANSPORT_HELPER", "1")
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	executable, _ := os.Executable()
	adapter := &ProcessAdapter{Home: t.TempDir(), ABI: "host", Executables: map[string]string{"byedpi": executable}}
	node := testNode(t, "byedpi", listener.Addr().(*net.TCPAddr).Port)
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	if err = adapter.Start(context.Background(), backend.NodeLaunch{Node: node}); err == nil {
		t.Fatal("foreign listener was accepted as transport readiness")
	}
	if observed, err := adapter.Observe(context.Background(), node.ID); err != nil || observed.State != "stopped" {
		t.Fatal("failed bind left a managed process", observed, err)
	}
}
func testNode(t *testing.T, kind string, port int) backend.NodePlan {
	t.Helper()
	id := kind + "-" + strings.Repeat("a", 32)
	name := "config.json"
	switch kind {
	case "olcrtc":
		name = "config.yaml"
	case "stormdns":
		name = "client_config.toml"
	}
	files := map[string]string{"built-in-proxies/" + kind + "/" + id + "/" + name: `{"args":"-d1 -s2"}`}
	metadata := map[string]string{"service-auth-user": "user", "service-auth-password": "password"}
	return backend.NodePlan{ID: id, Type: kind, Host: "127.0.0.1", Port: port, Files: files, Metadata: metadata}
}
func waitListener(t *testing.T, port int) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		connection, err := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), 30*time.Millisecond)
		if err == nil {
			_ = connection.Close()
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("helper listener never became ready")
}
func TestProcessLifetimeAndStopFence(t *testing.T) {
	t.Setenv("FLCLASHM_TRANSPORT_HELPER", "1")
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	adapter := &ProcessAdapter{Home: filepath.Join(t.TempDir(), "path with spaces"), ABI: "host", Executables: map[string]string{"byedpi": executable}}
	defer adapter.StopAll(context.Background())
	port, err := adapter.AllocatePort(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	node := testNode(t, "byedpi", port)
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	if err = adapter.Start(ctx, backend.NodeLaunch{Node: node}); err != nil {
		t.Fatal(err)
	}
	cancel()
	waitListener(t, port)
	observation, err := adapter.Observe(context.Background(), node.ID)
	if err != nil || observation.State != "running" {
		t.Fatal("request detached process", observation, err)
	}
	directory, _ := adapter.directory(node)
	raw, err := os.ReadFile(filepath.Join(directory, ".argv.json"))
	if err != nil {
		t.Fatal(err)
	}
	var args []string
	want := []string{"--ip", "127.0.0.1", "--port", strconv.Itoa(port), "--auth-file", filepath.Join(directory, "auth.txt"), "--no-udp", "-d1", "-s2"}
	if json.Unmarshal(raw, &args) != nil || !slices.Equal(args, want) {
		t.Fatalf("argv %s", raw)
	}
	if auth, err := os.ReadFile(filepath.Join(directory, "auth.txt")); err != nil || string(auth) != "user\npassword\n" {
		t.Fatalf("auth file %q, %v", auth, err)
	}
	if err = adapter.Stop(context.Background(), node.ID); err != nil {
		t.Fatal(err)
	}
	connection, err := net.DialTimeout("tcp", net.JoinHostPort(node.Host, strconv.Itoa(port)), 50*time.Millisecond)
	if err == nil {
		connection.Close()
		t.Fatal("successful stop left process listener alive")
	}
	observation, _ = adapter.Observe(context.Background(), node.ID)
	if observation.State != "stopped" {
		t.Fatal(observation)
	}
	if err = adapter.Start(context.Background(), backend.NodeLaunch{Node: node, Strategy: "--ip 0.0.0.0 -d1"}); err == nil {
		t.Fatal("runtime host accepted forbidden listener arguments")
	}
	probe := node.Clone()
	probe.ID += "-probe-" + strings.Repeat("b", 32)
	if err = adapter.Start(context.Background(), backend.NodeLaunch{Node: probe, Strategy: "-d1", Probe: true}); err != nil {
		t.Fatal(err)
	}
	waitListener(t, port)
	probeDirectory, _ := adapter.directory(probe)
	if auth, err := os.ReadFile(filepath.Join(probeDirectory, "auth.txt")); err != nil || string(auth) != "user\npassword\n" {
		t.Fatal("probe did not receive its node's service credentials", err)
	}
}
func TestQwdttArtifactsDNSAndArguments(t *testing.T) {
	t.Setenv("FLCLASHM_TRANSPORT_HELPER", "1")
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	compiler := compile.ExternalCompiler{}
	config, err := compile.ParseProfile(`proxies: [{name: qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, dns-server: system}]`)
	if err != nil {
		t.Fatal(err)
	}
	plans, err := compiler.Compile(context.Background(), config, compile.Object{})
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(plans[0])
	var node backend.NodePlan
	_ = json.Unmarshal(raw, &node)
	adapter := &ProcessAdapter{Home: t.TempDir(), ABI: "host", Executables: map[string]string{"qwdtt": executable}, PhysicalDNS: func(context.Context) ([]netip.Addr, error) {
		return []netip.Addr{netip.MustParseAddr("9.9.9.9")}, nil
	}}
	defer adapter.StopAll(context.Background())
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	directory, _ := adapter.directory(node)
	body, err := os.ReadFile(filepath.Join(directory, "config.json"))
	if err != nil || !strings.Contains(string(body), `"dns-server":"system"`) || !strings.Contains(string(body), `"go-dns":"operator"`) {
		t.Fatalf("prepared config %q %v", body, err)
	}
	if err = adapter.Start(context.Background(), backend.NodeLaunch{Node: node}); err != nil {
		t.Fatal(err)
	}
	waitListener(t, node.Port)
	argvRaw, err := os.ReadFile(filepath.Join(directory, ".argv.json"))
	if err != nil {
		t.Fatal(err)
	}
	var args []string
	if err = json.Unmarshal(argvRaw, &args); err != nil {
		t.Fatal(err)
	}
	if len(args) != 2 || args[0] != "-config" || args[1] != filepath.Join(directory, "config.json") {
		t.Fatalf("argv %v", args)
	}
	if strings.Contains(string(argvRaw), "secret") || strings.Contains(string(argvRaw), "user") {
		t.Fatal("secrets leaked into argv")
	}
	rendered, err := os.ReadFile(filepath.Join(directory, "config.json"))
	if err != nil || !strings.Contains(string(rendered), `"dns-server":"system"`) {
		t.Fatalf("rendered config %q %v", rendered, err)
	}
	// system означает DNS физической сети: host подставляет его при запуске.
	if !strings.Contains(string(rendered), `"dns-fallback":["9.9.9.9"]`) {
		t.Fatalf("rendered config lost the physical DNS: %q", rendered)
	}
	// Кэш кредов VK Teams лежит рядом с конфигурацией узла: путь знает host.
	if !strings.Contains(string(rendered), `"teams-cache":"`+filepath.Join(directory, "teams.json")+`"`) {
		t.Fatalf("rendered config lost the VK Teams cache path: %q", rendered)
	}
	if err = adapter.Stop(context.Background(), node.ID); err != nil {
		t.Fatal(err)
	}
}

// qwdttPlan собирает план узла qWDTT из одного прокси-описания.
func qwdttPlan(t *testing.T, proxy string) (backend.NodePlan, *ProcessAdapter, string) {
	t.Helper()
	config, err := compile.ParseProfile("proxies: [" + proxy + "]")
	if err != nil {
		t.Fatal(err)
	}
	plans, err := (&compile.ExternalCompiler{}).Compile(context.Background(), config, compile.Object{})
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(plans[0])
	var node backend.NodePlan
	_ = json.Unmarshal(raw, &node)
	adapter := &ProcessAdapter{Home: t.TempDir(), ABI: "host"}
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	directory, err := adapter.directory(node)
	if err != nil {
		t.Fatal(err)
	}
	return node, adapter, directory
}

func TestQwdttExplicitResolverSkipsPhysicalDNS(t *testing.T) {
	node, adapter, directory := qwdttPlan(t, `{name: qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, dns-server: '1.1.1.1:5353'}`)
	// Host без PhysicalDNS: явный резолвер профиля не должен от него зависеть.
	if err := adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	body, err := os.ReadFile(filepath.Join(directory, "config.json"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(body), `"go-dns":"custom:1.1.1.1:5353"`) {
		t.Fatalf("explicit resolver was not preserved: %q", body)
	}
	if strings.Contains(string(body), "dns-fallback") {
		t.Fatalf("explicit resolver gained a physical fallback: %q", body)
	}
}

func TestQwdttSystemResolverRequiresPhysicalDNS(t *testing.T) {
	node, adapter, directory := qwdttPlan(t, `{name: qw, type: qwdtt, server: vpn.example.com, port: 56003, password: secret, dns-server: system}`)
	if err := adapter.renderDNS(context.Background(), node, directory); err == nil {
		t.Fatal("system resolver accepted a missing physical DNS")
	}
}

func soarPlan(t *testing.T, proxy string) (backend.NodePlan, *ProcessAdapter, string) {
	t.Helper()
	config, err := compile.ParseProfile("proxies: [" + proxy + "]")
	if err != nil {
		t.Fatal(err)
	}
	plans, err := (&compile.ExternalCompiler{}).Compile(context.Background(), config, compile.Object{})
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(plans[0])
	var node backend.NodePlan
	_ = json.Unmarshal(raw, &node)
	adapter := &ProcessAdapter{Home: t.TempDir(), ABI: "host"}
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	directory, err := adapter.directory(node)
	if err != nil {
		t.Fatal(err)
	}
	return node, adapter, directory
}

func TestSoarArtifactsDNSAndNetworkChanges(t *testing.T) {
	t.Setenv("FLCLASHM_TRANSPORT_HELPER", "1")
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	const pubkey = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
	node, adapter, directory := soarPlan(t, `{name: soar, type: soar, zone: t.example.com, pubkey: '`+pubkey+`', resolvers: ['system', 'builtin:ru']}`)
	adapter.Executables = map[string]string{"soar": executable}
	currentDNS := []netip.Addr{netip.MustParseAddr("9.9.9.9")}
	adapter.PhysicalDNS = func(context.Context) ([]netip.Addr, error) {
		return currentDNS, nil
	}
	defer adapter.StopAll(context.Background())

	if err = adapter.Start(context.Background(), backend.NodeLaunch{Node: node}); err != nil {
		t.Fatal(err)
	}
	waitListener(t, node.Port)

	argvRaw, err := os.ReadFile(filepath.Join(directory, ".argv.json"))
	if err != nil {
		t.Fatal(err)
	}
	var args []string
	if err = json.Unmarshal(argvRaw, &args); err != nil {
		t.Fatal(err)
	}
	if len(args) != 2 || args[0] != "-config" || args[1] != filepath.Join(directory, "config.json") {
		t.Fatalf("argv %v", args)
	}
	if strings.Contains(string(argvRaw), pubkey) {
		t.Fatal("pubkey leaked into argv")
	}

	readRendered := func() map[string]any {
		t.Helper()
		raw, err := os.ReadFile(filepath.Join(directory, "config.json"))
		if err != nil {
			t.Fatal(err)
		}
		var out map[string]any
		if err := json.Unmarshal(raw, &out); err != nil {
			t.Fatal(err)
		}
		return out
	}

	first := readRendered()
	firstCache, _ := first["cache_path"].(string)
	if first["discover"] != true || firstCache == "" {
		t.Fatalf("expected discovery and cache_path, got %v", first)
	}
	resolvers, _ := first["resolvers"].([]any)
	if len(resolvers) != 1 || resolvers[0] != "9.9.9.9:53" {
		t.Fatalf("expected rendered physical DNS, got %v", first["resolvers"])
	}

	if err = adapter.Stop(context.Background(), node.ID); err != nil {
		t.Fatal(err)
	}

	// Network change updates rendered DNS idempotently from config.template.json and rotates cache key.
	currentDNS = []netip.Addr{netip.MustParseAddr("4.2.2.1")}
	if err = adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	second := readRendered()
	secondCache, _ := second["cache_path"].(string)
	resolvers, _ = second["resolvers"].([]any)
	if len(resolvers) != 1 || resolvers[0] != "4.2.2.1:53" {
		t.Fatalf("network DNS update failed: %v", second["resolvers"])
	}
	if secondCache == "" || secondCache == firstCache {
		t.Fatalf("cache_path did not rotate across physical DNS change: %q vs %q", firstCache, secondCache)
	}

	// Missing physical DNS with builtin fallback must still succeed using candidates.
	currentDNS = nil
	if err = adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatalf("soar with builtin fallback should tolerate missing physical DNS: %v", err)
	}
}

func TestSoarSystemOnlyRequiresPhysicalDNS(t *testing.T) {
	const pubkey = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
	node, adapter, directory := soarPlan(t, `{name: soar, type: soar, zone: t.example.com, pubkey: '`+pubkey+`', resolvers: ['system']}`)
	if err := adapter.renderDNS(context.Background(), node, directory); err == nil {
		t.Fatal("system-only soar accepted a missing physical DNS")
	}
}

func TestSoarSmallExplicitListWithSystemKeepsDiscoveryDisabled(t *testing.T) {
	const pubkey = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
	for _, explicitCount := range []int{15, 16} {
		t.Run(fmt.Sprintf("%d-explicit-with-system", explicitCount), func(t *testing.T) {
			resolvers := make([]string, 0, explicitCount+1)
			resolvers = append(resolvers, "'system'")
			for i := 1; i <= explicitCount; i++ {
				resolvers = append(resolvers, fmt.Sprintf("'198.51.100.%d'", i))
			}
			node, adapter, directory := soarPlan(t, `{name: soar, type: soar, zone: t.example.com, pubkey: '`+pubkey+`', resolvers: [`+strings.Join(resolvers, ", ")+`]}`)
			adapter.PhysicalDNS = func(context.Context) ([]netip.Addr, error) {
				return []netip.Addr{netip.MustParseAddr("9.9.9.9"), netip.MustParseAddr("4.2.2.1")}, nil
			}
			if err := adapter.renderDNS(context.Background(), node, directory); err != nil {
				t.Fatal(err)
			}
			raw, err := os.ReadFile(filepath.Join(directory, "config.json"))
			if err != nil {
				t.Fatal(err)
			}
			var out map[string]any
			if err := json.Unmarshal(raw, &out); err != nil {
				t.Fatal(err)
			}
			if out["discover"] != false {
				t.Fatalf("expanding system must not enable discovery for %d explicit IPs: %v", explicitCount, out)
			}
			if cands, _ := out["candidates"].([]any); len(cands) != 0 {
				t.Fatalf("expected no candidates when discovery is off, got %v", cands)
			}
			if _, hasCache := out["cache_path"]; hasCache {
				t.Fatalf("unexpected cache_path when discovery is off: %v", out["cache_path"])
			}
			if direct, _ := out["resolvers"].([]any); len(direct) != explicitCount+2 {
				t.Fatalf("expected %d direct resolvers, got %d", explicitCount+2, len(direct))
			}
		})
	}
}

func TestSoarExplicitBeforeSystemPreservesExplicitPort(t *testing.T) {
	const pubkey = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
	node, adapter, directory := soarPlan(t, `{name: soar, type: soar, zone: t.example.com, pubkey: '`+pubkey+`', resolvers: ['1.1.1.1:5353', 'system']}`)
	adapter.PhysicalDNS = func(context.Context) ([]netip.Addr, error) {
		return []netip.Addr{netip.MustParseAddr("1.1.1.1"), netip.MustParseAddr("9.9.9.9")}, nil
	}
	if err := adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(filepath.Join(directory, "config.json"))
	if err != nil {
		t.Fatal(err)
	}
	var out map[string]any
	if err := json.Unmarshal(raw, &out); err != nil {
		t.Fatal(err)
	}
	direct, _ := out["resolvers"].([]any)
	if len(direct) != 2 || direct[0] != "1.1.1.1:5353" || direct[1] != "9.9.9.9:53" {
		t.Fatalf("explicit port before system was overwritten: %v", direct)
	}
}

func TestOlcRTCSystemDNSUpdatesAcrossSleepAndNetworkChange(t *testing.T) {
	compiler := compile.ExternalCompiler{}
	config, err := compile.ParseProfile(`proxies: [{name: rtc, type: olcrtc, provider: jitsi, room: room, encryption-key: '` + strings.Repeat("a", 64) + `'}]`)
	if err != nil {
		t.Fatal(err)
	}
	plans, err := compiler.Compile(context.Background(), config, compile.Object{})
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(plans[0])
	var node backend.NodePlan
	_ = json.Unmarshal(raw, &node)

	currentDNS := []netip.Addr{netip.MustParseAddr("192.0.2.10")}
	adapter := &ProcessAdapter{
		Home:        t.TempDir(),
		ABI:         "host",
		PhysicalDNS: func(context.Context) ([]netip.Addr, error) { return currentDNS, nil },
	}
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	directory, err := adapter.directory(node)
	if err != nil {
		t.Fatal(err)
	}
	// First wake on Wi-Fi writes 192.0.2.10:53 into config.yaml.
	if err = adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	body, err := os.ReadFile(filepath.Join(directory, "config.yaml"))
	if err != nil || !strings.Contains(string(body), `"dns":"192.0.2.10:53"`) {
		t.Fatalf("first wake DNS not rendered: %q (%v)", body, err)
	}
	// Node sleeps, network switches to cellular DNS without Prepare, then wakes again.
	currentDNS = []netip.Addr{netip.MustParseAddr("198.51.100.20")}
	if err = adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	body, err = os.ReadFile(filepath.Join(directory, "config.yaml"))
	if err != nil || !strings.Contains(string(body), `"dns":"198.51.100.20:53"`) {
		t.Fatalf("second wake kept stale DNS after network change: %q (%v)", body, err)
	}
}

func TestArtifactsDNSAndCacheInvalidation(t *testing.T) {
	compiler := compile.ExternalCompiler{}
	config, err := compile.ParseProfile(`proxies: [{name: storm, type: stormdns, domains: [example.com], encryption: none, encryption-key: key, resolvers: [system, '1.1.1.1']}]`)
	if err != nil {
		t.Fatal(err)
	}
	plans, err := compiler.Compile(context.Background(), config, compile.Object{})
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(plans[0])
	var node backend.NodePlan
	_ = json.Unmarshal(raw, &node)
	physical := []netip.Addr{netip.MustParseAddr("9.9.9.9"), netip.MustParseAddr("9.9.9.9")}
	adapter := &ProcessAdapter{Home: t.TempDir(), ABI: "host", PhysicalDNS: func(context.Context) ([]netip.Addr, error) { return physical, nil }}
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	directory, _ := adapter.directory(node)
	if err = adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	body, err := os.ReadFile(filepath.Join(directory, "client_resolvers.txt"))
	if err != nil || string(body) != "9.9.9.9\n1.1.1.1\n" {
		t.Fatalf("rendered DNS %q %v", body, err)
	}
	cache := filepath.Join(directory, "cache", node.Metadata["cache-fingerprint"], "logs")
	if err = os.MkdirAll(cache, 0700); err != nil {
		t.Fatal(err)
	}
	sentinel := filepath.Join(cache, "mtu.log")
	if err = os.WriteFile(sentinel, []byte("old"), 0600); err != nil {
		t.Fatal(err)
	}
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	if err = adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	if _, err = os.Stat(sentinel); err != nil {
		t.Fatal("unchanged physical DNS destroyed cache")
	}
	physical = []netip.Addr{netip.MustParseAddr("8.8.8.8")}
	if err = adapter.Prepare(context.Background(), node); err != nil {
		t.Fatal(err)
	}
	if err = adapter.renderDNS(context.Background(), node, directory); err != nil {
		t.Fatal(err)
	}
	if _, err = os.Stat(sentinel); !os.IsNotExist(err) {
		t.Fatal("physical DNS change retained MTU cache", err)
	}
	node.Files = map[string]string{"../../outside": "secret"}
	if err = adapter.Prepare(context.Background(), node); err == nil {
		t.Fatal("artifact escaped node directory")
	}
}

func TestProcessDiesWithServiceHost(t *testing.T) {
	if runtime.GOOS != "linux" && runtime.GOOS != "android" {
		t.Skip("Linux/Android parent-death mechanism")
	}
	t.Setenv("FLCLASHM_TRANSPORT_HELPER", "1")
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	adapter := &ProcessAdapter{}
	port, err := adapter.AllocatePort(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	parent := exec.Command(executable, "--backend-parent", t.TempDir(), strconv.Itoa(port))
	input, err := parent.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err = parent.Start(); err != nil {
		t.Fatal(err)
	}
	defer parent.Process.Kill()
	waitListener(t, port)
	if err = input.Close(); err != nil {
		t.Fatal(err)
	}
	if err = parent.Wait(); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		connection, err := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), 30*time.Millisecond)
		if err != nil {
			return
		}
		connection.Close()
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("transport survived its service host")
}

func TestOlcRTCStopLeavesRoomAndStillFencesStuckChildren(t *testing.T) {
	for _, mode := range []string{"graceful", "stuck"} {
		t.Run(mode, func(t *testing.T) {
			directory := t.TempDir()
			executable, err := os.Executable()
			if err != nil {
				t.Fatal(err)
			}
			command := exec.Command(executable)
			command.Dir = directory
			command.Env = append(os.Environ(), "FLCLASHM_TRANSPORT_HELPER=1", "FLCLASHM_TRANSPORT_SHUTDOWN="+mode)
			if err = command.Start(); err != nil {
				t.Fatal(err)
			}
			p := &process{command: command, graceful: true, done: make(chan struct{})}
			go func() { p.exitErr = command.Wait(); close(p.done) }()
			defer func() { _ = command.Process.Kill(); <-p.done }()
			deadline := time.Now().Add(5 * time.Second)
			for {
				if _, err := os.Stat(filepath.Join(directory, "ready")); err == nil {
					break
				}
				if time.Now().After(deadline) {
					t.Fatal("helper did not start")
				}
				time.Sleep(5 * time.Millisecond)
			}
			adapter := &ProcessAdapter{processes: map[string]*process{"olcrtc-test": p}}
			ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
			defer cancel()
			stopped := make(chan error, 1)
			go func() { stopped <- adapter.Stop(ctx, "olcrtc-test") }()
			if mode == "stuck" {
				deadline := time.Now().Add(time.Second)
				for {
					if _, err := os.Stat(filepath.Join(directory, "interrupt-received")); err == nil {
						break
					}
					if time.Now().After(deadline) {
						t.Fatal("child did not receive interrupt")
					}
					time.Sleep(5 * time.Millisecond)
				}
				observed := make(chan error, 1)
				go func() { _, err := adapter.Observe(context.Background(), "other-node"); observed <- err }()
				select {
				case err := <-observed:
					if err != nil {
						t.Fatal(err)
					}
				case <-time.After(500 * time.Millisecond):
					t.Fatal("OlcRTC shutdown blocked another node")
				}
			}
			if err = <-stopped; err != nil {
				t.Fatal(err)
			}
			select {
			case <-p.done:
			default:
				t.Fatal("stop returned before child exit")
			}
			_, left := os.Stat(filepath.Join(directory, "left-room"))
			if (left == nil) != (mode == "graceful") {
				t.Fatal("provider room cleanup did not match shutdown mode", left)
			}
			if len(adapter.processes) != 0 {
				t.Fatal("stopped child retained")
			}
		})
	}
}
