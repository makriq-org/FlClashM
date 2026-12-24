//go:build android

package main

import "context"

func (backendEngine) SystemDNS(ctx context.Context, addresses []string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if engine.Connected() {
		servers := normalizeSystemDNSServersPortable(addresses)
		if err := engine.UpdateNetwork(ctx, servers, false); err != nil {
			return err
		}
		_ = engine.ClearDNSCache(ctx)
	}
	return ctx.Err()
}
