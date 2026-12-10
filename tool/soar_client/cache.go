package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"sync"
)

type fileResolverCache struct {
	mu   sync.Mutex
	path string
}

func (c *fileResolverCache) Load() []string {
	if c == nil || c.path == "" {
		return nil
	}
	raw, err := os.ReadFile(c.path)
	if err != nil {
		return nil
	}
	var resolvers []string
	if err := json.Unmarshal(raw, &resolvers); err != nil {
		return nil
	}
	return resolvers
}

func (c *fileResolverCache) Store(resolvers []string) {
	c.storeIf(resolvers, nil)
}

func (c *fileResolverCache) storeIf(resolvers []string, allow func() bool) {
	if c == nil || c.path == "" {
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if allow != nil && !allow() {
		return
	}
	if err := os.MkdirAll(filepath.Dir(c.path), 0700); err != nil {
		return
	}
	data, err := json.Marshal(resolvers)
	if err != nil {
		return
	}
	tmp, err := os.CreateTemp(filepath.Dir(c.path), ".soar-cache-*")
	if err != nil {
		return
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()
	if err = tmp.Chmod(0600); err == nil {
		_, err = tmp.Write(data)
	}
	if err == nil {
		err = tmp.Sync()
	}
	if err == nil {
		err = tmp.Close()
	} else {
		_ = tmp.Close()
	}
	if err == nil {
		if err = os.Rename(tmpName, c.path); err == nil {
			cleanup = false
		}
	}
}

type guardedResolverCache struct {
	base  *fileResolverCache
	allow func() bool
}

func (g *guardedResolverCache) Load() []string {
	return g.base.Load()
}

func (g *guardedResolverCache) Store(resolvers []string) {
	g.base.storeIf(resolvers, g.allow)
}
