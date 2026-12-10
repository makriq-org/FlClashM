package main

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"log/slog"
	"net"
	"net/netip"
	"os"
	"os/signal"
	"strings"
	"syscall"

	"github.com/getlantern/soar"
)

type socksConfig struct {
	Listen   string `json:"listen"`
	Username string `json:"username"`
	Password string `json:"password"`
}

type fileConfig struct {
	Zone       string      `json:"zone"`
	Pubkey     string      `json:"pubkey"`
	Resolvers  []string    `json:"resolvers"`
	Candidates []string    `json:"candidates"`
	Discover   bool        `json:"discover"`
	TCP        string      `json:"tcp"`
	CachePath  string      `json:"cache_path"`
	Socks      socksConfig `json:"socks"`
}

func loadConfig(path string) (fileConfig, ed25519.PublicKey, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return fileConfig{}, nil, err
	}
	var cfg fileConfig
	if err := json.Unmarshal(raw, &cfg); err != nil {
		return fileConfig{}, nil, fmt.Errorf("parse config: %w", err)
	}
	cfg.Zone = strings.TrimSpace(cfg.Zone)
	if cfg.Zone == "" {
		return fileConfig{}, nil, errors.New("zone is required")
	}
	keyBytes, err := base64.StdEncoding.DecodeString(strings.TrimSpace(cfg.Pubkey))
	if err != nil || len(keyBytes) != ed25519.PublicKeySize {
		return fileConfig{}, nil, errors.New("pubkey must be a base64-encoded 32-byte Ed25519 public key")
	}
	tcp := strings.ToLower(strings.TrimSpace(cfg.TCP))
	if tcp == "" {
		tcp = "auto"
	}
	switch tcp {
	case "auto", "on", "only", "off":
		cfg.TCP = tcp
	default:
		return fileConfig{}, nil, fmt.Errorf("invalid tcp mode %q", cfg.TCP)
	}
	if len(cfg.Resolvers) == 0 && !cfg.Discover && len(cfg.Candidates) == 0 {
		return fileConfig{}, nil, errors.New("resolvers or discovery candidates are required")
	}
	if cfg.Socks.Username == "" || cfg.Socks.Password == "" {
		return fileConfig{}, nil, errors.New("socks username and password are required")
	}
	addrPort, err := netip.ParseAddrPort(strings.TrimSpace(cfg.Socks.Listen))
	if err != nil || !addrPort.Addr().IsLoopback() || addrPort.Port() == 0 {
		return fileConfig{}, nil, errors.New("socks listen address must be a loopback host:port")
	}
	cfg.Socks.Listen = addrPort.String()
	return cfg, ed25519.PublicKey(keyBytes), nil
}

func buildSoarConfig(cfg fileConfig, key ed25519.PublicKey, logger *slog.Logger, cache soar.ResolverCache) soar.Config {
	discoverEnabled := cfg.Discover || len(cfg.Candidates) > 0
	if !discoverEnabled {
		cache = nil
	}
	return soar.Config{
		Zone:       cfg.Zone,
		ServerKey:  key,
		Resolvers:  cfg.Resolvers,
		TCP:        cfg.TCP,
		MaxStreams: soarMaxStreams,
		Discovery: soar.Discovery{
			Enabled:    discoverEnabled,
			Candidates: cfg.Candidates,
			Cache:      cache,
		},
		Logger: logger,
	}
}

func run(ctx context.Context, cfg fileConfig, key ed25519.PublicKey, logger *slog.Logger) error {
	ln, err := net.Listen("tcp", cfg.Socks.Listen)
	if err != nil {
		return fmt.Errorf("listen %s: %w", cfg.Socks.Listen, err)
	}
	return runWithListener(ctx, ln, cfg, key, logger)
}

func runWithListener(ctx context.Context, ln net.Listener, cfg fileConfig, key ed25519.PublicKey, logger *slog.Logger) error {
	defer ln.Close()

	var baseCache *fileResolverCache
	if strings.TrimSpace(cfg.CachePath) != "" {
		baseCache = &fileResolverCache{path: cfg.CachePath}
	}
	dialer, err := newSoarDialerWithCacheGuard(func(canStore func() bool) (dialClient, error) {
		var cache soar.ResolverCache
		if baseCache != nil {
			cache = &guardedResolverCache{base: baseCache, allow: canStore}
		}
		return soar.NewClient(buildSoarConfig(cfg, key, logger, cache))
	})
	if err != nil {
		return fmt.Errorf("create soar client: %w", err)
	}
	defer dialer.Close()

	// Log hygiene: never log zone, pubkey, or SOCKS5 credentials.
	logger.Info("soar socks5 listening", "listen", ln.Addr().String(), "resolvers", len(cfg.Resolvers), "candidates", len(cfg.Candidates), "discover", cfg.Discover || len(cfg.Candidates) > 0, "tcp", cfg.TCP)

	server := &socks5Server{
		username: cfg.Socks.Username,
		password: cfg.Socks.Password,
		dial:     dialer.DialContext,
	}
	return server.serve(ctx, ln)
}

func main() {
	configPath := flag.String("config", "", "path to JSON configuration file")
	flag.Parse()

	logger := slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{Level: slog.LevelWarn}))
	if strings.TrimSpace(*configPath) == "" {
		fmt.Fprintln(os.Stderr, "soar-client: -config is required")
		os.Exit(2)
	}

	cfg, key, err := loadConfig(*configPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "soar-client: %v\n", err)
		os.Exit(1)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	if err := run(ctx, cfg, key, logger); err != nil && !errors.Is(err, context.Canceled) {
		fmt.Fprintf(os.Stderr, "soar-client: %v\n", err)
		os.Exit(1)
	}
}
