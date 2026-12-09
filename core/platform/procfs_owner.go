//go:build linux

package platform

import (
	"bufio"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"os"
	"strconv"
	"strings"
)

// SocketOwnerFromProcFS requires an unambiguous owner across all matching
// socket rows. The display-name lookup in procfs.go uses a looser match.
func SocketOwnerFromProcFS(protocol string, source, destination netip.AddrPort) (int, error) {
	if protocol != "tcp" && protocol != "udp" {
		return -1, nil
	}
	sourceIP, destinationIP := source.Addr().Unmap(), destination.Addr().Unmap()
	if !sourceIP.IsValid() || !destinationIP.IsValid() || sourceIP.Is4() != destinationIP.Is4() {
		return -1, nil
	}
	files := []string{"/proc/net/" + protocol + "6"}
	if sourceIP.Is4() {
		files = append(files, "/proc/net/"+protocol)
	}
	owner := -1
	for _, path := range files {
		file, err := os.Open(path)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return -1, err
		}
		ipv6 := strings.HasSuffix(path, "6")
		uid, ambiguous, err := scanSocketOwner(bufio.NewScanner(file), protocol, source, destination, ipv6)
		_ = file.Close()
		if err != nil {
			return -1, err
		}
		if ambiguous || (uid >= 0 && owner >= 0 && uid != owner) {
			return -1, nil
		}
		if uid >= 0 {
			owner = uid
		}
	}
	return owner, nil
}

func scanSocketOwner(rows *bufio.Scanner, protocol string, source, destination netip.AddrPort, ipv6 bool) (int, bool, error) {
	endpoint := func(ip netip.Addr, port uint16) string {
		address := net.IP(ip.AsSlice())
		if ipv6 {
			address = address.To16()
		} else {
			address = address.To4()
		}
		return fmt.Sprintf("%X:%04X", nativeEndianIP(address), port)
	}
	local := endpoint(source.Addr(), source.Port())
	remote := endpoint(destination.Addr(), destination.Port())
	wildcard := netip.IPv4Unspecified()
	if ipv6 {
		wildcard = netip.IPv6Unspecified()
	}
	localWildcard := endpoint(wildcard, source.Port())
	remoteWildcard := endpoint(wildcard, 0)
	owner := -1
	for rows.Scan() {
		fields := strings.Fields(rows.Text())
		if len(fields) < 10 || fields[9] == "0" {
			continue
		}
		match := strings.EqualFold(fields[1], local) && strings.EqualFold(fields[2], remote)
		if protocol == "udp" && strings.EqualFold(fields[2], remoteWildcard) {
			match = strings.EqualFold(fields[1], local) || strings.EqualFold(fields[1], localWildcard)
		}
		if !match {
			continue
		}
		uid, err := strconv.Atoi(fields[7])
		if err != nil || uid < 0 || (owner >= 0 && uid != owner) {
			return -1, true, nil
		}
		owner = uid
	}
	return owner, false, rows.Err()
}
