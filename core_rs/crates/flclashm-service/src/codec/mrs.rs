//! Pure-Rust MRS v1 (Mihomo Rule Set) binary format encoder and decoder.
//!
//! Direct port of Go `core/profilecodec/mrs.go` and `dumpMrs` from `dump.go`.

use std::io::{Cursor, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ruzstd::decoding::StreamingDecoder;

use super::rules::MAX_RESOURCE_BYTES;

/// Zstandard magic header bytes.
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// MRS v1 uncompressed magic header bytes.
pub const MRS_MAGIC: [u8; 4] = [b'M', b'R', b'S', 1];

/// Maximum domain trie depth allowed when decoding MRS files.
const MAX_TRIE_DEPTH: u16 = 4096;

/// Rule-set behavior classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleBehavior {
    Domain = 0,
    IpCidr = 1,
    Classical = 2,
}

impl RuleBehavior {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Domain => "domain",
            Self::IpCidr => "ipcidr",
            Self::Classical => "classical",
        }
    }

    pub const fn byte(self) -> u8 {
        self as u8
    }
}

/// Rule-set serialization format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleFormat {
    Yaml,
    Text,
    Mrs,
}

impl RuleFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yaml => "yaml",
            Self::Text => "text",
            Self::Mrs => "mrs",
        }
    }
}

/// Encodes domain or IP-CIDR keys into a zstd-compressed MRS v1 binary blob.
pub fn encode_mrs(behavior: RuleBehavior, keys: &[String]) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&MRS_MAGIC);
    raw.push(behavior.byte());

    match behavior {
        RuleBehavior::Domain => {
            let (leaves, bitmap, labels, count) = build_domain_trie(keys)?;
            raw.extend_from_slice(&(count as u64).to_be_bytes());
            raw.extend_from_slice(&0u64.to_be_bytes()); // reserved metadata
            raw.push(1); // version
            write_words(&mut raw, &leaves);
            write_words(&mut raw, &bitmap);
            raw.extend_from_slice(&(labels.len() as u64).to_be_bytes());
            raw.extend_from_slice(&labels);
        }
        RuleBehavior::IpCidr => {
            let ranges = build_ip_ranges(keys)?;
            raw.extend_from_slice(&(ranges.len() as u64).to_be_bytes());
            raw.extend_from_slice(&0u64.to_be_bytes()); // reserved metadata
            raw.push(1); // version
            raw.extend_from_slice(&(ranges.len() as u64).to_be_bytes());
            for (from, to) in ranges {
                raw.extend_from_slice(&from);
                raw.extend_from_slice(&to);
            }
        }
        RuleBehavior::Classical => {
            return Err("rule set is not a readable mrs file".to_owned());
        }
    }

    Ok(encode_zstd_raw_frame(&raw))
}

/// Encodes `raw` as an RFC 8878 Zstandard frame using raw blocks (100% pure Rust,
/// decodable by any standard zstd decoder including `ruzstd` and Go `klauspost/compress/zstd`).
fn encode_zstd_raw_frame(raw: &[u8]) -> Vec<u8> {
    const BLOCK_SIZE: usize = 65_536;
    let mut out = Vec::with_capacity(raw.len() + 32);
    out.extend_from_slice(&ZSTD_MAGIC);
    // FHD = Single_Segment_Flag (0x20) | Frame_Content_Size_Flag=2 (4 bytes, 0x80) = 0xA0.
    out.push(0xA0);
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());

    if raw.is_empty() {
        // Last_Block = 1, Block_Type = Raw (0), Block_Size = 0.
        out.extend_from_slice(&[0x01, 0x00, 0x00]);
        return out;
    }

    let chunks: Vec<&[u8]> = raw.chunks(BLOCK_SIZE).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        let header: u32 = ((chunk.len() as u32) << 3) | u32::from(is_last);
        let bytes = header.to_le_bytes();
        out.extend_from_slice(&bytes[..3]);
        out.extend_from_slice(chunk);
    }
    out
}

/// Decompresses and dumps an MRS v1 binary blob to newline-separated text lines.
pub fn dump_mrs(buf: &[u8]) -> Result<(RuleBehavior, Vec<u8>), String> {
    if buf.len() > MAX_RESOURCE_BYTES {
        return Err("resource exceeds 16 MiB limit".to_owned());
    }
    if !buf.starts_with(&ZSTD_MAGIC) {
        return Err("rule set is not a readable mrs file".to_owned());
    }

    // Reject frames declaring a window larger than MAX_RESOURCE_BYTES before allocating.
    if buf.len() >= 6 {
        let fhd = buf[4];
        let single_segment = (fhd & 0x20) != 0;
        if !single_segment {
            let wd = buf[5];
            let exponent = (wd >> 3) as u32;
            let mantissa = (wd & 0x07) as u64;
            let base = 1u64.checked_shl(10 + exponent).unwrap_or(u64::MAX);
            let window = base.saturating_add((base >> 3).saturating_mul(mantissa));
            if window > MAX_RESOURCE_BYTES as u64 {
                return Err("rule set is not a readable mrs file".to_owned());
            }
        }
    }

    let mut decoder = StreamingDecoder::new(Cursor::new(buf))
        .map_err(|_| "rule set is not a readable mrs file".to_owned())?;
    let mut raw = Vec::new();
    decoder
        .by_ref()
        .take((MAX_RESOURCE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|_| "rule set is not a readable mrs file".to_owned())?;
    if raw.len() > MAX_RESOURCE_BYTES {
        return Err("resource exceeds 16 MiB limit".to_owned());
    }
    if raw.len() < 21 || raw[..4] != MRS_MAGIC {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    let behavior = match raw[4] {
        0 => RuleBehavior::Domain,
        1 => RuleBehavior::IpCidr,
        _ => return Err("rule set is not a readable mrs file".to_owned()),
    };
    let count = u64::from_be_bytes(
        raw[5..13]
            .try_into()
            .map_err(|_| "rule set is not a readable mrs file".to_owned())?,
    );
    if count == 0 || count > MAX_RESOURCE_BYTES as u64 {
        return Err("rule set is not a readable mrs file".to_owned());
    }

    let mut slice = &raw[13..];
    // reserved metadata
    let _ = take_slice(&mut slice, 1)?;
    if slice.is_empty() || slice[0] != 1 {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    slice = &slice[1..];

    let mut writer = BoundedTextWriter::default();
    if behavior == RuleBehavior::IpCidr {
        let ranges = take_slice(&mut slice, 32)?;
        if ranges.is_empty() || !slice.is_empty() {
            return Err("rule set is not a readable mrs file".to_owned());
        }
        for chunk in ranges.as_chunks::<32>().0 {
            let from_bytes: [u8; 16] = chunk[..16]
                .try_into()
                .map_err(|_| "rule set is not a readable mrs file".to_owned())?;
            let to_bytes: [u8; 16] = chunk[16..32]
                .try_into()
                .map_err(|_| "rule set is not a readable mrs file".to_owned())?;
            let from = unmap_ipv6(Ipv6Addr::from(from_bytes));
            let to = unmap_ipv6(Ipv6Addr::from(to_bytes));
            match (from, to) {
                (IpAddr::V4(f), IpAddr::V4(t)) if f <= t => {
                    write_ipv4_range_cidrs(u32::from(f), u32::from(t), &mut writer)?;
                }
                (IpAddr::V6(f), IpAddr::V6(t)) if f <= t => {
                    write_ipv6_range_cidrs(u128::from(f), u128::from(t), &mut writer)?;
                }
                _ => return Err("rule set is not a readable mrs file".to_owned()),
            }
        }
        return Ok((behavior, writer.buf));
    }

    let leaves = take_slice(&mut slice, 8)?;
    if leaves.is_empty() {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    let bitmap = take_slice(&mut slice, 8)?;
    if bitmap.is_empty() {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    let labels = take_slice(&mut slice, 1)?;
    if labels.is_empty() || !slice.is_empty() {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    let nodes = labels.len() + 1;
    if leaves.len() / 8 < nodes.div_ceil(64) || bitmap.len() / 8 < (2 * nodes - 1).div_ceil(64) {
        return Err("rule set is not a readable mrs file".to_owned());
    }

    let mut depths = vec![0u16; nodes];
    let mut next = 1usize;
    let mut position = 0usize;
    let mut total = 0usize;
    let mut entries = 0usize;
    for node in 0..nodes {
        if node >= next {
            return Err("rule set is not a readable mrs file".to_owned());
        }
        if node > 0 && read_bit(leaves, node) {
            total = total.saturating_add(usize::from(depths[node]) + 1);
            entries += 1;
            if total > MAX_RESOURCE_BYTES {
                return Err("resource exceeds 16 MiB limit".to_owned());
            }
        }
        loop {
            if position >= 2 * nodes - 1 {
                return Err("rule set is not a readable mrs file".to_owned());
            }
            let end = read_bit(bitmap, position);
            position += 1;
            if end {
                break;
            }
            if next >= nodes || depths[node] >= MAX_TRIE_DEPTH {
                return Err("rule set is not a readable mrs file".to_owned());
            }
            depths[next] = depths[node] + 1;
            next += 1;
        }
    }
    if next != nodes || entries == 0 {
        return Err("rule set is not a readable mrs file".to_owned());
    }

    dump_domain_trie(leaves, bitmap, labels, &mut writer)?;
    if writer.buf.is_empty() || std::str::from_utf8(&writer.buf).is_err() {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    Ok((behavior, writer.buf))
}

#[derive(Default)]
struct BoundedTextWriter {
    buf: Vec<u8>,
}

impl BoundedTextWriter {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() > MAX_RESOURCE_BYTES.saturating_sub(self.buf.len()) {
            return Err("resource exceeds 16 MiB limit".to_owned());
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }
}

fn take_slice<'a>(raw: &mut &'a [u8], width: usize) -> Result<&'a [u8], String> {
    if raw.len() < 8 {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    let n = u64::from_be_bytes(
        raw[..8]
            .try_into()
            .map_err(|_| "rule set is not a readable mrs file".to_owned())?,
    );
    *raw = &raw[8..];
    if n > (raw.len() / width) as u64 {
        return Err("rule set is not a readable mrs file".to_owned());
    }
    let size = (n as usize) * width;
    let out = &raw[..size];
    *raw = &raw[size..];
    Ok(out)
}

fn read_bit(words: &[u8], index: usize) -> bool {
    let offset = (index / 64) * 8;
    if offset + 8 > words.len() {
        return false;
    }
    let word = u64::from_be_bytes([
        words[offset],
        words[offset + 1],
        words[offset + 2],
        words[offset + 3],
        words[offset + 4],
        words[offset + 5],
        words[offset + 6],
        words[offset + 7],
    ]);
    (word & (1u64 << (index % 64))) != 0
}

fn write_words(out: &mut Vec<u8>, words: &[u64]) {
    out.extend_from_slice(&(words.len() as u64).to_be_bytes());
    for &w in words {
        out.extend_from_slice(&w.to_be_bytes());
    }
}

fn set_bit(words: &mut Vec<u64>, index: usize) {
    let idx = index >> 6;
    if words.len() <= idx {
        words.resize(idx + 1, 0);
    }
    words[idx] |= 1u64 << (index & 63);
}

fn ensure_bit_slot(words: &mut Vec<u64>, index: usize) {
    let idx = index >> 6;
    if words.len() <= idx {
        words.resize(idx + 1, 0);
    }
}

fn check_domain_pattern(domain: &str) -> bool {
    if domain.is_empty() || domain.ends_with('.') {
        return false;
    }
    if domain.chars().any(char::is_whitespace) || domain.contains('/') {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    let single = labels.len() == 1;
    for (i, label) in labels.iter().enumerate() {
        if i > 0 && label.is_empty() {
            return false;
        }
        if label.contains('+') && (*label != "+" || i != 0 || single) {
            return false;
        }
        if label.contains('*') && *label != "*" {
            return false;
        }
    }
    true
}

fn reverse_chars(s: &str) -> Vec<u8> {
    s.chars().rev().collect::<String>().into_bytes()
}

type DomainTrieParts = (Vec<u64>, Vec<u64>, Vec<u8>, usize);

fn build_domain_trie(domains: &[String]) -> Result<DomainTrieParts, String> {
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(domains.len());
    for raw in domains {
        let d = raw.trim();
        if d.is_empty() {
            continue;
        }
        if !check_domain_pattern(d) {
            return Err("rule set has no usable entries".to_owned());
        }
        let pattern = d.to_lowercase();
        let mut rev = reverse_chars(&pattern);
        if pattern.starts_with("+.") {
            keys.push(rev[..rev.len() - 2].to_vec());
        } else if pattern.starts_with('.') {
            rev.push(b'+');
        }
        keys.push(rev);
    }
    if keys.is_empty() {
        return Err("rule set has no usable entries".to_owned());
    }
    keys.sort();
    keys.dedup();

    let mut leaves = Vec::new();
    let mut bitmap = Vec::new();
    let mut labels = Vec::new();

    let mut queue = vec![(0usize, keys.len())];
    let mut next = Vec::new();
    let mut l_idx = 0usize;
    let mut node_id = 0usize;
    let mut col = 0usize;

    while !queue.is_empty() {
        next.clear();
        for &(mut start, end) in &queue {
            ensure_bit_slot(&mut leaves, node_id);
            if start < end && keys[start].len() == col {
                set_bit(&mut leaves, node_id);
                start += 1;
            }
            let mut j = start;
            while j < end {
                let from = j;
                let b = keys[from][col];
                while j < end && keys[j][col] == b {
                    j += 1;
                }
                next.push((from, j));
                labels.push(b);
                ensure_bit_slot(&mut bitmap, l_idx);
                l_idx += 1;
            }
            set_bit(&mut bitmap, l_idx);
            l_idx += 1;
            node_id += 1;
        }
        std::mem::swap(&mut queue, &mut next);
        col += 1;
    }

    Ok((leaves, bitmap, labels, keys.len()))
}

fn matchable_domain_key(key: &[u8], terminal: bool) -> bool {
    if key.is_empty() {
        return false;
    }
    let (suffix, before) = if key[key.len() - 1] == b'+' {
        (true, &key[..key.len() - 1])
    } else {
        (false, key)
    };
    if !terminal && !suffix {
        return false;
    }
    if before.contains(&b'+') {
        return false;
    }
    for i in 0..key.len().saturating_sub(1) {
        if key[i] == b'*' && key[i + 1] != b'.' {
            return false;
        }
    }
    true
}

fn dump_domain_trie(
    leaves: &[u8],
    bitmap: &[u8],
    labels: &[u8],
    writer: &mut BoundedTextWriter,
) -> Result<(), String> {
    let nodes = labels.len() + 1;
    let mut child_start = vec![0usize; nodes];
    let mut child_end = vec![0usize; nodes];
    let mut edge_idx = 0usize;
    let mut bm_idx = 0usize;
    for node in 0..nodes {
        child_start[node] = edge_idx;
        while !read_bit(bitmap, bm_idx) {
            edge_idx += 1;
            bm_idx += 1;
        }
        child_end[node] = edge_idx;
        bm_idx += 1;
    }

    let mut stack: Vec<(usize, usize)> = vec![(0, child_start[0])];
    let mut key: Vec<u8> = Vec::new();

    while let Some((node, edge)) = stack.last_mut() {
        let cur_node = *node;
        if *edge == child_start[cur_node] {
            let is_leaf = cur_node > 0 && read_bit(leaves, cur_node);
            if matchable_domain_key(&key, is_leaf) {
                let trimmed =
                    if key.len() >= 2 && key[key.len() - 1] == b'+' && key[key.len() - 2] == b'.' {
                        &key[..key.len() - 1]
                    } else {
                        &key[..]
                    };
                let text = std::str::from_utf8(trimmed)
                    .map_err(|_| "rule set is not a readable mrs file".to_owned())?;
                let rev = reverse_chars(text);
                writer.write_bytes(&rev)?;
                writer.write_bytes(b"\n")?;
            }
        }
        if *edge < child_end[cur_node] {
            let e = *edge;
            *edge += 1;
            let child = e + 1;
            key.push(labels[e]);
            stack.push((child, child_start[child]));
        } else {
            stack.pop();
            key.pop();
        }
    }
    Ok(())
}

fn unmap_ipv6(v6: Ipv6Addr) -> IpAddr {
    if let Some(v4) = v6.to_ipv4_mapped() {
        IpAddr::V4(v4)
    } else {
        IpAddr::V6(v6)
    }
}

pub(crate) fn parse_cidr_prefix(entry: &str) -> Option<(IpAddr, u8)> {
    let trimmed = entry.trim();
    if let Some((addr_str, bits_str)) = trimmed.split_once('/') {
        let addr: IpAddr = addr_str.parse().ok()?;
        let bits: u8 = bits_str.parse().ok()?;
        let max_bits = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if bits > max_bits {
            return None;
        }
        Some((addr, bits))
    } else {
        let addr: IpAddr = trimmed.parse().ok()?;
        let bits = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        Some((addr, bits))
    }
}

type IpRangePair = ([u8; 16], [u8; 16]);

fn build_ip_ranges(cidrs: &[String]) -> Result<Vec<IpRangePair>, String> {
    let mut v4: Vec<(u32, u32)> = Vec::new();
    let mut v6: Vec<(u128, u128)> = Vec::new();

    for entry in cidrs {
        let (addr, bits) =
            parse_cidr_prefix(entry).ok_or_else(|| "rule set has no usable entries".to_owned())?;
        match addr {
            IpAddr::V4(a) => {
                let raw = u32::from(a);
                let host_bits = 32 - u32::from(bits);
                let mask = if host_bits == 32 {
                    u32::MAX
                } else {
                    (1u32 << host_bits) - 1
                };
                let from = raw & !mask;
                let to = from | mask;
                v4.push((from, to));
            }
            IpAddr::V6(a) => {
                if let Some(mapped) = a.to_ipv4_mapped() {
                    if bits < 96 {
                        return Err("rule set has no usable entries".to_owned());
                    }
                    let v4_bits = bits - 96;
                    let raw = u32::from(mapped);
                    let host_bits = 32 - u32::from(v4_bits);
                    let mask = if host_bits == 32 {
                        u32::MAX
                    } else {
                        (1u32 << host_bits) - 1
                    };
                    let from = raw & !mask;
                    let to = from | mask;
                    v4.push((from, to));
                } else {
                    let raw = u128::from(a);
                    let host_bits = 128 - u32::from(bits);
                    let mask = if host_bits == 128 {
                        u128::MAX
                    } else {
                        (1u128 << host_bits) - 1
                    };
                    let from = raw & !mask;
                    let to = from | mask;
                    v6.push((from, to));
                }
            }
        }
    }

    if v4.is_empty() && v6.is_empty() {
        return Err("rule set has no usable entries".to_owned());
    }

    v4.sort();
    let mut merged_v4: Vec<(u32, u32)> = Vec::with_capacity(v4.len());
    for (from, to) in v4 {
        if let Some((_, last_to)) = merged_v4.last_mut()
            && u64::from(from) <= u64::from(*last_to) + 1
        {
            if to > *last_to {
                *last_to = to;
            }
            continue;
        }
        merged_v4.push((from, to));
    }

    v6.sort();
    let mut merged_v6: Vec<(u128, u128)> = Vec::with_capacity(v6.len());
    for (from, to) in v6 {
        if let Some((_, last_to)) = merged_v6.last_mut()
            && (*last_to == u128::MAX || from <= *last_to + 1)
        {
            if to > *last_to {
                *last_to = to;
            }
            continue;
        }
        merged_v6.push((from, to));
    }

    let mut out = Vec::with_capacity(merged_v4.len() + merged_v6.len());
    for (from, to) in merged_v4 {
        out.push((
            Ipv4Addr::from(from).to_ipv6_mapped().octets(),
            Ipv4Addr::from(to).to_ipv6_mapped().octets(),
        ));
    }
    for (from, to) in merged_v6 {
        out.push((from.to_be_bytes(), to.to_be_bytes()));
    }
    Ok(out)
}

fn write_ipv4_range_cidrs(
    from: u32,
    to: u32,
    writer: &mut BoundedTextWriter,
) -> Result<(), String> {
    let mut cur = u64::from(from);
    let end = u64::from(to);
    while cur <= end {
        let tz = if cur == 0 {
            32u32
        } else {
            (cur as u32).trailing_zeros()
        };
        let rem = end - cur + 1;
        let max_shift = 63 - rem.leading_zeros();
        let shift = tz.min(max_shift);
        let addr = Ipv4Addr::from(cur as u32);
        let line = format!("{addr}/{}\n", 32 - shift);
        writer.write_bytes(line.as_bytes())?;
        cur += 1u64 << shift;
    }
    Ok(())
}

fn write_ipv6_range_cidrs(
    from: u128,
    to: u128,
    writer: &mut BoundedTextWriter,
) -> Result<(), String> {
    let mut cur = from;
    while cur <= to {
        let tz = if cur == 0 { 128 } else { cur.trailing_zeros() };
        let diff = to - cur;
        let max_shift = match diff.checked_add(1) {
            None => 128,
            Some(rem) => 127 - rem.leading_zeros(),
        };
        let shift = tz.min(max_shift);
        let addr = Ipv6Addr::from(cur);
        let line = format!("{addr}/{}\n", 128 - shift);
        writer.write_bytes(line.as_bytes())?;
        if shift == 128 {
            break;
        }
        match cur.checked_add(1u128 << shift) {
            Some(next) => cur = next,
            None => break,
        }
    }
    Ok(())
}
