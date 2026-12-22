package compile

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"errors"
	"net"
	"strconv"
	"strings"
)

// buildSoar компилирует публичный контракт Soar в приватный шаблон JSON.
//
// Секреты (учётка локального SOCKS5) попадают только в файл, который host
// пишет с правами 0600; в argv процесса их нет.
func (e *ExternalCompiler) buildSoar(ctx context.Context, raw Object, node *Node, serviceUser, servicePassword string) error {
	zone := strings.TrimRight(strings.ToLower(strings.TrimSpace(text(raw["zone"]))), ".")
	if !stormDomain.MatchString(zone) {
		return errors.New("invalid Soar zone")
	}
	// Soar encodes a 34-byte ClientHello (2-byte sid + 32-byte X25519 pubkey) as
	// 55 base32 chars under the zone within SafeQName (101 bytes): 101 - len(zone) - 1 >= 55.
	if len(zone) > 45 {
		return errors.New("Soar zone is too long to carry a handshake (max 45 characters)")
	}

	pubkey, err := required(raw, "pubkey")
	if err != nil {
		return errors.New("Soar pubkey must be a nonempty trimmed string")
	}
	decodedKey, err := base64.StdEncoding.DecodeString(pubkey)
	if err != nil || len(decodedKey) != ed25519.PublicKeySize {
		return errors.New("Soar pubkey must be a base64-encoded 32-byte Ed25519 public key")
	}

	tcp := strings.ToLower(strings.TrimSpace(text(raw["tcp"])))
	if tcp == "" {
		tcp = "auto"
	}
	if !contains([]string{"auto", "on", "only", "off"}, tcp) {
		return errors.New("Soar tcp must be auto, on, only, or off")
	}

	plan, err := e.soarResolvers(ctx, raw["resolvers"])
	if err != nil {
		return err
	}

	node.Metadata["depends-on-system-dns"] = strconv.FormatBool(plan.HasSystem)
	node.Metadata["soar-discover"] = strconv.FormatBool(plan.Discover)
	node.Metadata["display-tcp"] = tcp
	native := Object{
		"zone":       zone,
		"pubkey":     pubkey,
		"resolvers":  plan.Direct,
		"candidates": plan.Candidates,
		"discover":   plan.Discover,
		"tcp":        tcp,
		"socks": Object{
			"listen":   net.JoinHostPort(node.Host, strconv.Itoa(node.Port)),
			"username": serviceUser,
			"password": servicePassword,
		},
	}
	return artifact(node, "config.template.json", native)
}
