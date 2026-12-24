package main

import (
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
)

// A UI resource name is resolved against the current engine namespace. The UI
// never supplies a platform path, and the catalog/journal are outside this
// reader's filesystem capabilities.
func readBackendProviderResource(ctx context.Context, name, kind string) ([]byte, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if kind != "proxy" && kind != "rule" {
		return nil, errors.New("unsupported provider type")
	}
	home := engine.HomeDir()
	var path string
	if engine.Connected() {
		info, err := engine.Provider(ctx, name)
		if err != nil || info == nil {
			return nil, errors.New("provider has no cached resource")
		}
		if !strings.EqualFold(info.Type, kind) {
			return nil, errors.New("provider has no cached resource")
		}
		vehicle := strings.ToLower(info.VehicleType)
		if vehicle == "compatible" || vehicle == "inline" {
			return nil, errors.New("provider has no cached resource")
		}
		path = info.Path
	}
	if path == "" {
		return nil, errors.New("provider has no cached resource")
	}
	return readTrustedProviderCache(ctx, home, path)
}

func readTrustedProviderCache(ctx context.Context, home, path string) ([]byte, error) {
	const maxBytes = 16 << 20
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if !filepath.IsAbs(path) {
		path = filepath.Join(home, path)
	}
	// New compiler caches and pre-migration caches have separate trusted roots.
	for _, directory := range []string{filepath.Join(home, "profiles", "providers"), filepath.Join(home, "providers")} {
		relative, err := filepath.Rel(directory, path)
		if err != nil || !filepath.IsLocal(relative) {
			continue
		}
		root, err := os.OpenRoot(directory)
		if err != nil {
			return nil, err
		}
		defer root.Close()
		file, err := root.Open(relative)
		if err != nil {
			return nil, err
		}
		defer file.Close()
		info, err := file.Stat()
		if err != nil {
			return nil, err
		}
		if !info.Mode().IsRegular() || info.Size() > maxBytes {
			return nil, errors.New("provider resource is not a bounded regular file")
		}
		data, err := io.ReadAll(io.LimitReader(file, maxBytes+1))
		if err != nil {
			return nil, err
		}
		if len(data) > maxBytes {
			return nil, errors.New("provider resource exceeds size limit")
		}
		return data, ctx.Err()
	}
	return nil, errors.New("provider resource is outside the trusted cache")
}
