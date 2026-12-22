package compile

import (
	"context"
	"encoding/base64"
	"strings"
	"testing"
)

func TestValidateExternalProxy(t *testing.T) {
	ext := &ExternalCompiler{}
	ctx := context.Background()

	if handled, err := ext.ValidateExternalProxy(ctx, map[string]any{"type": "vless", "name": "v"}); handled || err != nil {
		t.Fatalf("expected standard proxy not handled, got handled=%v err=%v", handled, err)
	}

	soarPubkey := base64.StdEncoding.EncodeToString(make([]byte, 32))
	hexKey := strings.Repeat("a", 64)
	validCases := []map[string]any{
		{"name": "b", "type": "byedpi"},
		{"name": "s", "type": "soar", "zone": "t.example.com", "pubkey": soarPubkey},
		{"name": "o", "type": "olcrtc", "provider": "vkcalls", "room": "123", "encryption-key": hexKey},
		{"name": "d", "type": "stormdns", "domains": []any{"d.example.com"}, "encryption": "chacha20", "encryption-key": hexKey},
		{"name": "q", "type": "qwdtt", "server": "1.2.3.4", "port": 443, "password": "secret"},
		{"name": "n", "type": "naiveproxy", "server": "example.com", "port": 443, "username": "u", "password": "p"},
	}
	for _, tc := range validCases {
		handled, err := ext.ValidateExternalProxy(ctx, tc)
		if !handled || err != nil {
			t.Fatalf("valid %v failed: handled=%v err=%v", tc["type"], handled, err)
		}
	}

	invalidCases := []map[string]any{
		{"name": "s", "type": "soar", "zone": "t.example.com"},
		{"name": "o", "type": "olcrtc", "provider": "unknown", "room": "123", "encryption-key": "secret"},
		{"name": "b", "type": "byedpi", "server": "127.0.0.1"},
	}
	for _, tc := range invalidCases {
		handled, err := ext.ValidateExternalProxy(ctx, tc)
		if !handled || err == nil {
			t.Fatalf("invalid %v unexpectedly succeeded: handled=%v err=%v", tc["type"], handled, err)
		}
	}
}
