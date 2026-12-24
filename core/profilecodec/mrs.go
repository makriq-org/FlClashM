package profilecodec

import (
	"bytes"
	"encoding/binary"
	"math/bits"
	"net/netip"
	"slices"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/klauspost/compress/zstd"
)

type ruleBehavior uint8

const (
	behaviorDomain ruleBehavior = iota
	behaviorIPCIDR
	behaviorClassical
)

func (b ruleBehavior) String() string {
	switch b {
	case behaviorDomain:
		return "Domain"
	case behaviorIPCIDR:
		return "IPCIDR"
	default:
		return "Classical"
	}
}

func (b ruleBehavior) Byte() byte {
	return byte(b)
}

type ruleFormat uint8

const (
	formatYaml ruleFormat = iota
	formatText
	formatMrs
)

var mrsMagicBytes = [4]byte{'M', 'R', 'S', 1}

func encodeMrs(behavior ruleBehavior, keys []string) ([]byte, error) {
	var raw bytes.Buffer
	raw.Write(mrsMagicBytes[:])
	raw.WriteByte(behavior.Byte())

	switch behavior {
	case behaviorDomain:
		leaves, bitmap, labels, count, err := buildDomainTrie(keys)
		if err != nil {
			return nil, err
		}
		raw.Write(binary.BigEndian.AppendUint64(nil, uint64(count)))
		raw.Write(binary.BigEndian.AppendUint64(nil, 0)) // reserved metadata
		raw.WriteByte(1)                                 // version
		writeWords(&raw, leaves)
		writeWords(&raw, bitmap)
		raw.Write(binary.BigEndian.AppendUint64(nil, uint64(len(labels))))
		raw.Write(labels)
	case behaviorIPCIDR:
		ranges, err := buildIPRanges(keys)
		if err != nil {
			return nil, err
		}
		raw.Write(binary.BigEndian.AppendUint64(nil, uint64(len(ranges))))
		raw.Write(binary.BigEndian.AppendUint64(nil, 0)) // reserved metadata
		raw.WriteByte(1)                                 // version
		raw.Write(binary.BigEndian.AppendUint64(nil, uint64(len(ranges))))
		for _, r := range ranges {
			raw.Write(r.from[:])
			raw.Write(r.to[:])
		}
	default:
		return nil, errRuleSetInvalid
	}

	encoder, err := zstd.NewWriter(nil, zstd.WithEncoderConcurrency(1))
	if err != nil {
		return nil, err
	}
	defer encoder.Close()
	return encoder.EncodeAll(raw.Bytes(), nil), nil
}

func writeWords(out *bytes.Buffer, words []uint64) {
	out.Write(binary.BigEndian.AppendUint64(nil, uint64(len(words))))
	var buf [8]byte
	for _, w := range words {
		binary.BigEndian.PutUint64(buf[:], w)
		out.Write(buf[:])
	}
}

func checkDomainPattern(domain string) bool {
	if domain == "" || strings.HasSuffix(domain, ".") {
		return false
	}
	if strings.IndexFunc(domain, unicode.IsSpace) != -1 || strings.ContainsRune(domain, '/') {
		return false
	}
	labels := strings.Split(domain, ".")
	single := len(labels) == 1
	for i, label := range labels {
		if i > 0 && label == "" {
			return false
		}
		if strings.ContainsRune(label, '+') {
			if label != "+" || i != 0 || single {
				return false
			}
		}
		if strings.ContainsRune(label, '*') && label != "*" {
			return false
		}
	}
	return true
}

func reverseRunes(s string) []byte {
	runes := []rune(s)
	for i, j := 0, len(runes)-1; i < j; i, j = i+1, j-1 {
		runes[i], runes[j] = runes[j], runes[i]
	}
	return []byte(string(runes))
}

func setBit(words *[]uint64, i int) {
	idx := i >> 6
	for len(*words) <= idx {
		*words = append(*words, 0)
	}
	(*words)[idx] |= uint64(1) << uint(i&63)
}

func ensureBitSlot(words *[]uint64, i int) {
	idx := i >> 6
	for len(*words) <= idx {
		*words = append(*words, 0)
	}
}

func buildDomainTrie(domains []string) (leaves []uint64, bitmap []uint64, labels []byte, count int, err error) {
	keys := make([][]byte, 0, len(domains))
	for _, d := range domains {
		d = strings.TrimSpace(d)
		if d == "" {
			continue
		}
		if !checkDomainPattern(d) {
			return nil, nil, nil, 0, errRuleSetEmpty
		}
		pattern := strings.ToLower(d)
		rev := reverseRunes(pattern)
		if strings.HasPrefix(pattern, "+.") {
			keys = append(keys, rev[:len(rev)-2])
		} else if strings.HasPrefix(pattern, ".") {
			rev = append(rev, '+')
		}
		keys = append(keys, rev)
	}
	if len(keys) == 0 {
		return nil, nil, nil, 0, errRuleSetEmpty
	}
	slices.SortFunc(keys, bytes.Compare)
	keys = slices.CompactFunc(keys, bytes.Equal)

	type span struct{ start, end int }
	queue := []span{{0, len(keys)}}
	var next []span
	lIdx := 0
	nodeID := 0
	col := 0

	for len(queue) > 0 {
		next = next[:0]
		for _, sp := range queue {
			start, end := sp.start, sp.end
			ensureBitSlot(&leaves, nodeID)
			if start < end && len(keys[start]) == col {
				setBit(&leaves, nodeID)
				start++
			}
			for j := start; j < end; {
				from := j
				b := keys[from][col]
				for j < end && keys[j][col] == b {
					j++
				}
				next = append(next, span{from, j})
				labels = append(labels, b)
				ensureBitSlot(&bitmap, lIdx)
				lIdx++
			}
			setBit(&bitmap, lIdx)
			lIdx++
			nodeID++
		}
		queue, next = next, queue
		col++
	}
	return leaves, bitmap, labels, len(keys), nil
}

type ipRange16 struct {
	from [16]byte
	to   [16]byte
	isV4 bool
}

type u128 struct {
	hi, lo uint64
}

func u128FromBytes(b [16]byte) u128 {
	return u128{
		hi: binary.BigEndian.Uint64(b[:8]),
		lo: binary.BigEndian.Uint64(b[8:]),
	}
}

func (a u128) toBytes() [16]byte {
	var b [16]byte
	binary.BigEndian.PutUint64(b[:8], a.hi)
	binary.BigEndian.PutUint64(b[8:], a.lo)
	return b
}

func u128Cmp(a, b u128) int {
	if a.hi != b.hi {
		if a.hi < b.hi {
			return -1
		}
		return 1
	}
	if a.lo != b.lo {
		if a.lo < b.lo {
			return -1
		}
		return 1
	}
	return 0
}

func u128Add1(a u128) (u128, bool) {
	lo, carry := bits.Add64(a.lo, 1, 0)
	hi, ov := bits.Add64(a.hi, 0, carry)
	return u128{hi, lo}, ov == 0
}

func u128Sub(a, b u128) u128 {
	lo, borrow := bits.Sub64(a.lo, b.lo, 0)
	hi, _ := bits.Sub64(a.hi, b.hi, borrow)
	return u128{hi, lo}
}

func u128AddPow2(a u128, shift uint) (u128, bool) {
	if shift >= 128 {
		return u128{}, false
	}
	var add u128
	if shift < 64 {
		add.lo = uint64(1) << shift
	} else {
		add.hi = uint64(1) << (shift - 64)
	}
	lo, carry := bits.Add64(a.lo, add.lo, 0)
	hi, ov := bits.Add64(a.hi, add.hi, carry)
	return u128{hi, lo}, ov == 0
}

func u128TrailingZeros(a u128) uint {
	if a.lo != 0 {
		return uint(bits.TrailingZeros64(a.lo))
	}
	if a.hi != 0 {
		return 64 + uint(bits.TrailingZeros64(a.hi))
	}
	return 128
}

func u128BitLen(a u128) uint {
	if a.hi != 0 {
		return 64 + uint(bits.Len64(a.hi))
	}
	return uint(bits.Len64(a.lo))
}

func buildIPRanges(cidrs []string) ([]ipRange16, error) {
	type rangeV4 struct{ from, to uint32 }
	type rangeV6 struct{ from, to u128 }
	var v4 []rangeV4
	var v6 []rangeV6

	for _, entry := range cidrs {
		p, err := netip.ParsePrefix(strings.TrimSpace(entry))
		if err != nil {
			addr, addrErr := netip.ParseAddr(strings.TrimSpace(entry))
			if addrErr != nil {
				return nil, errRuleSetEmpty
			}
			addr = addr.WithZone("").Unmap()
			p = netip.PrefixFrom(addr, addr.BitLen())
		}
		if !p.IsValid() {
			return nil, errRuleSetEmpty
		}
		p = p.Masked()
		bits := p.Bits()
		is4In6 := p.Addr().Is4In6()
		addr := p.Addr().WithZone("").Unmap()
		if addr.Is4() {
			if is4In6 {
				bits -= 96
			}
			if bits < 0 || bits > 32 {
				return nil, errRuleSetEmpty
			}
			b := addr.As4()
			from := binary.BigEndian.Uint32(b[:])
			hostBits := uint(32 - bits)
			var mask uint32
			if hostBits == 32 {
				mask = ^uint32(0)
			} else {
				mask = (uint32(1) << hostBits) - 1
			}
			v4 = append(v4, rangeV4{from: from, to: from | mask})
		} else {
			if bits < 0 || bits > 128 {
				return nil, errRuleSetEmpty
			}
			from := u128FromBytes(addr.As16())
			hostBits := uint(128 - bits)
			to := from
			if hostBits == 128 {
				to = u128{hi: ^uint64(0), lo: ^uint64(0)}
			} else if hostBits >= 64 {
				to.lo = ^uint64(0)
				to.hi |= (uint64(1) << (hostBits - 64)) - 1
			} else if hostBits > 0 {
				to.lo |= (uint64(1) << hostBits) - 1
			}
			v6 = append(v6, rangeV6{from: from, to: to})
		}
	}
	if len(v4) == 0 && len(v6) == 0 {
		return nil, errRuleSetEmpty
	}

	slices.SortFunc(v4, func(a, b rangeV4) int {
		if a.from != b.from {
			if a.from < b.from {
				return -1
			}
			return 1
		}
		if a.to < b.to {
			return -1
		}
		if a.to > b.to {
			return 1
		}
		return 0
	})
	mergedV4 := v4[:0]
	for _, r := range v4 {
		if len(mergedV4) == 0 {
			mergedV4 = append(mergedV4, r)
			continue
		}
		last := &mergedV4[len(mergedV4)-1]
		if uint64(r.from) <= uint64(last.to)+1 {
			if r.to > last.to {
				last.to = r.to
			}
		} else {
			mergedV4 = append(mergedV4, r)
		}
	}

	slices.SortFunc(v6, func(a, b rangeV6) int {
		if c := u128Cmp(a.from, b.from); c != 0 {
			return c
		}
		return u128Cmp(a.to, b.to)
	})
	mergedV6 := v6[:0]
	for _, r := range v6 {
		if len(mergedV6) == 0 {
			mergedV6 = append(mergedV6, r)
			continue
		}
		last := &mergedV6[len(mergedV6)-1]
		nextFrom, ok := u128Add1(last.to)
		if !ok || u128Cmp(r.from, nextFrom) <= 0 {
			if u128Cmp(r.to, last.to) > 0 {
				last.to = r.to
			}
		} else {
			mergedV6 = append(mergedV6, r)
		}
	}

	out := make([]ipRange16, 0, len(mergedV4)+len(mergedV6))
	for _, r := range mergedV4 {
		var fb, tb [4]byte
		binary.BigEndian.PutUint32(fb[:], r.from)
		binary.BigEndian.PutUint32(tb[:], r.to)
		out = append(out, ipRange16{
			from: netip.AddrFrom4(fb).As16(),
			to:   netip.AddrFrom4(tb).As16(),
			isV4: true,
		})
	}
	for _, r := range mergedV6 {
		out = append(out, ipRange16{
			from: r.from.toBytes(),
			to:   r.to.toBytes(),
		})
	}
	return out, nil
}

func writeIPRangeCIDRs(from, to netip.Addr, w *ruleTextWriter) error {
	if from.Is4() {
		fb := from.As4()
		tb := to.As4()
		cur := uint64(binary.BigEndian.Uint32(fb[:]))
		end := uint64(binary.BigEndian.Uint32(tb[:]))
		for cur <= end {
			tz := uint(bits.TrailingZeros32(uint32(cur)))
			if cur == 0 {
				tz = 32
			}
			rem := end - cur + 1
			maxShift := uint(bits.Len64(rem) - 1)
			shift := min(tz, maxShift)
			var ab [4]byte
			binary.BigEndian.PutUint32(ab[:], uint32(cur))
			prefix := netip.PrefixFrom(netip.AddrFrom4(ab), int(32-shift))
			if _, err := w.Write([]byte(prefix.String() + "\n")); err != nil {
				return err
			}
			cur += uint64(1) << shift
		}
		return nil
	}

	cur := u128FromBytes(from.As16())
	end := u128FromBytes(to.As16())
	for u128Cmp(cur, end) <= 0 {
		tz := u128TrailingZeros(cur)
		diff := u128Sub(end, cur)
		rem, ok := u128Add1(diff)
		var maxShift uint
		if !ok {
			maxShift = 128
		} else {
			maxShift = u128BitLen(rem) - 1
		}
		shift := min(tz, maxShift)
		prefix := netip.PrefixFrom(netip.AddrFrom16(cur.toBytes()), int(128-shift))
		if _, err := w.Write([]byte(prefix.String() + "\n")); err != nil {
			return err
		}
		next, ok := u128AddPow2(cur, shift)
		if !ok {
			break
		}
		cur = next
	}
	return nil
}

func matchableDomainKey(key []byte, terminal bool) bool {
	if len(key) == 0 {
		return false
	}
	suffix := false
	before := key
	if key[len(key)-1] == '+' {
		suffix = true
		before = key[:len(key)-1]
	}
	if !terminal && !suffix {
		return false
	}
	if bytes.IndexByte(before, '+') != -1 {
		return false
	}
	for i := 0; i+1 < len(key); i++ {
		if key[i] == '*' && key[i+1] != '.' {
			return false
		}
	}
	return true
}

func dumpDomainTrie(leaves, bitmap, labels []byte, w *ruleTextWriter) error {
	nodes := len(labels) + 1
	bit := func(words []byte, index int) bool {
		return binary.BigEndian.Uint64(words[index/64*8:])&(uint64(1)<<uint(index%64)) != 0
	}

	childStart := make([]int, nodes)
	childEnd := make([]int, nodes)
	edgeIdx := 0
	bmIdx := 0
	for node := 0; node < nodes; node++ {
		childStart[node] = edgeIdx
		for !bit(bitmap, bmIdx) {
			edgeIdx++
			bmIdx++
		}
		childEnd[node] = edgeIdx
		bmIdx++
	}

	type frame struct {
		node int
		edge int
	}
	stack := []frame{{node: 0, edge: childStart[0]}}
	var key []byte

	for len(stack) > 0 {
		top := &stack[len(stack)-1]
		if top.edge == childStart[top.node] {
			isLeaf := top.node > 0 && bit(leaves, top.node)
			if matchableDomainKey(key, isLeaf) {
				trimmed := key
				if len(trimmed) >= 2 && trimmed[len(trimmed)-1] == '+' && trimmed[len(trimmed)-2] == '.' {
					trimmed = trimmed[:len(trimmed)-1]
				}
				if !utf8.Valid(trimmed) {
					return errRuleSetInvalid
				}
				rev := reverseRunes(string(trimmed))
				if _, err := w.Write(rev); err != nil {
					return err
				}
				if _, err := w.Write([]byte{'\n'}); err != nil {
					return err
				}
			}
		}
		if top.edge < childEnd[top.node] {
			e := top.edge
			top.edge++
			child := e + 1
			key = append(key, labels[e])
			stack = append(stack, frame{node: child, edge: childStart[child]})
		} else {
			stack = stack[:len(stack)-1]
			if len(key) > 0 {
				key = key[:len(key)-1]
			}
		}
	}
	return nil
}
