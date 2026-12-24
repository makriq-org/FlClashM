package main

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"time"

	"github.com/metacubex/bbolt"
)

// Called only inside the coordinator effect queue. Immutable RuntimePlans and
// provider files can still be referenced by recovery, so never unlink those.
func clearBackendCache(ctx context.Context, raw json.RawMessage) error {
	var params struct {
		ProfileID string `json:"profileId"`
	}
	if err := decodeDiagnosticParams(raw, &params); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if engine.Connected() {
		if err := engine.ClearDNSCache(ctx); err != nil {
			return err
		}
	}
	home := engine.HomeDir()
	if home == "" {
		return nil
	}
	cachePath := filepath.Join(home, "cache.db")
	if _, err := os.Stat(cachePath); err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		return err
	}
	db, err := bbolt.Open(cachePath, 0o600, &bbolt.Options{Timeout: time.Second})
	if err != nil {
		return err
	}
	defer db.Close()
	return clearTransientCache(db)
}

func clearTransientCache(db *bbolt.DB) error {
	if db == nil {
		return nil
	}
	return db.Update(func(tx *bbolt.Tx) error {
		// Selected proxies and fake-IP allocations remain valid live state.
		for _, name := range []string{"etag", "subscriptioninfo", "storage"} {
			if err := tx.DeleteBucket([]byte(name)); err != nil && !errors.Is(err, bbolt.ErrBucketNotFound) {
				return err
			}
		}
		return nil
	})
}

func collectBackendCache(ctx context.Context, raw json.RawMessage) error {
	if err := decodeDiagnosticParams(raw, &struct{}{}); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	home := engine.HomeDir()
	if home == "" {
		return nil
	}
	return removeObsoleteCache(filepath.Join(home, ".cache"))
}

func removeObsoleteCache(path string) error {
	info, err := os.Lstat(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() {
		return nil
	}
	return os.Remove(path)
}
