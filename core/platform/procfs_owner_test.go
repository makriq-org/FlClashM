//go:build linux

package platform

import (
	"bufio"
	"fmt"
	"net"
	"net/netip"
	"strings"
	"testing"
)

func TestProcFSSocketOwnerMatchesBothEndpoints(t *testing.T) {
	source := netip.MustParseAddrPort("172.19.0.1:5300")
	first := netip.MustParseAddrPort("192.0.2.1:53")
	second := netip.MustParseAddrPort("192.0.2.2:53")
	row := func(from, to netip.AddrPort, uid int) string {
		hex := func(addr netip.AddrPort) string {
			return fmt.Sprintf("%X:%04X", nativeEndianIP(net.IP(addr.Addr().AsSlice()).To4()), addr.Port())
		}
		return fmt.Sprintf("0: %s %s 01 00000000:00000000 00:00000000 00000000 %d 0 42\n",
			hex(from), hex(to), uid)
	}
	fixture := row(source, first, 10111) + row(source, second, 10222)
	uid, ambiguous, err := scanSocketOwner(bufio.NewScanner(strings.NewReader(fixture)), "tcp", source, second, false)
	if uid != 10222 || ambiguous || err != nil {
		t.Fatalf("owner = %d, ambiguous = %t, err = %v", uid, ambiguous, err)
	}

	// Case-insensitive hex matching.
	uid, ambiguous, err = scanSocketOwner(bufio.NewScanner(strings.NewReader(strings.ToLower(fixture))), "tcp", source, second, false)
	if uid != 10222 || ambiguous || err != nil {
		t.Fatalf("lowercase owner = %d, ambiguous = %t, err = %v", uid, ambiguous, err)
	}

	// Ambiguous UDP wildcard socket with different UID must be rejected.
	fixture += row(netip.MustParseAddrPort("0.0.0.0:5300"), netip.MustParseAddrPort("0.0.0.0:0"), 10333)
	uid, ambiguous, err = scanSocketOwner(bufio.NewScanner(strings.NewReader(fixture)), "udp", source, second, false)
	if uid != -1 || !ambiguous || err != nil {
		t.Fatalf("owner = %d, ambiguous = %t, err = %v", uid, ambiguous, err)
	}
}
