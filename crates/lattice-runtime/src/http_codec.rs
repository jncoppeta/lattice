//! Pure-Rust, zero-unsafe RFC 1951 (DEFLATE), RFC 1950 (zlib), RFC 1952 (gzip)
//! decompression with strict output-size capping enforced during inflate, plus
//! RFC 9110 `Retry-After` parsing (delta-seconds and HTTP-date).

/// Default maximum decompressed HTTP response body size (16 MiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

const MAX_BITS: usize = 15;
const MAX_LCODES: usize = 286;
const MAX_DCODES: usize = 30;
const FIX_LCODES: usize = 288;
const CODE_LEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u64,
    bit_count: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    #[inline]
    fn fill(&mut self, needed: u32) {
        while self.bit_count < needed && self.byte_pos < self.data.len() {
            self.bit_buf |= (self.data[self.byte_pos] as u64) << self.bit_count;
            self.byte_pos += 1;
            self.bit_count += 8;
        }
    }

    #[inline]
    fn read_bit(&mut self) -> Result<u32, String> {
        if self.bit_count == 0 {
            if self.byte_pos >= self.data.len() {
                return Err("unexpected EOF in deflate stream".into());
            }
            self.bit_buf = self.data[self.byte_pos] as u64;
            self.byte_pos += 1;
            self.bit_count = 8;
        }
        let bit = (self.bit_buf & 1) as u32;
        self.bit_buf >>= 1;
        self.bit_count -= 1;
        Ok(bit)
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.fill(n);
        if self.bit_count < n {
            return Err("unexpected EOF in deflate stream".into());
        }
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    /// Discards any remaining bits in the current partial byte and rewinds any
    /// pre-fetched whole bytes so `byte_pos` points at the exact next unread byte.
    fn align_to_byte(&mut self) {
        let discard = self.bit_count % 8;
        self.bit_buf >>= discard;
        self.bit_count -= discard;
        let unread_whole_bytes = (self.bit_count / 8) as usize;
        self.byte_pos = self.byte_pos.saturating_sub(unread_whole_bytes);
        self.bit_buf = 0;
        self.bit_count = 0;
    }

    fn read_aligned_u16_le(&mut self) -> Result<u16, String> {
        if self.byte_pos + 2 > self.data.len() {
            return Err("unexpected EOF reading stored deflate block header".into());
        }
        let v = u16::from_le_bytes([self.data[self.byte_pos], self.data[self.byte_pos + 1]]);
        self.byte_pos += 2;
        Ok(v)
    }

    fn read_aligned_slice(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .byte_pos
            .checked_add(len)
            .ok_or_else(|| "deflate stored block length overflow".to_string())?;
        if end > self.data.len() {
            return Err("unexpected EOF reading stored deflate block payload".into());
        }
        let slice = &self.data[self.byte_pos..end];
        self.byte_pos = end;
        Ok(slice)
    }
}

struct HuffmanTree {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
}

impl HuffmanTree {
    fn from_lengths(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; MAX_BITS + 1];
        for &len in lengths {
            let l = len as usize;
            if l > MAX_BITS {
                return Err(format!("invalid Huffman code length {l} > {MAX_BITS}"));
            }
            counts[l] = counts[l].saturating_add(1);
        }

        // Verify tree is not oversubscribed (RFC 1951 §3.2.2).
        let mut left: i32 = 1;
        for len in 1..=MAX_BITS {
            left <<= 1;
            left -= counts[len] as i32;
            if left < 0 {
                return Err("oversubscribed Huffman code table in deflate stream".into());
            }
        }

        let mut offsets = [0usize; MAX_BITS + 1];
        for len in 1..MAX_BITS {
            offsets[len + 1] = offsets[len] + counts[len] as usize;
        }

        let total_assigned: usize = counts[1..=MAX_BITS].iter().map(|&c| c as usize).sum();
        let mut symbols = vec![0u16; total_assigned];
        for (sym, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let l = len as usize;
                symbols[offsets[l]] = sym as u16;
                offsets[l] += 1;
            }
        }

        Ok(Self { counts, symbols })
    }

    fn fixed_lit_len() -> Self {
        let mut lengths = [0u8; FIX_LCODES];
        lengths[..144].fill(8);
        lengths[144..256].fill(9);
        lengths[256..280].fill(7);
        lengths[280..288].fill(8);
        Self::from_lengths(&lengths).expect("fixed lit/len Huffman table is valid")
    }

    fn fixed_dist() -> Self {
        let lengths = [5u8; 32];
        Self::from_lengths(&lengths).expect("fixed distance Huffman table is valid")
    }

    #[inline]
    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: usize = 0;
        for len in 1..=MAX_BITS {
            code |= reader.read_bit()? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid Huffman symbol in deflate stream".into())
    }
}

fn decode_huffman_block(
    reader: &mut BitReader<'_>,
    lit_len_tree: &HuffmanTree,
    dist_tree: &HuffmanTree,
    out: &mut Vec<u8>,
    max_output_bytes: usize,
) -> Result<(), String> {
    loop {
        let sym = lit_len_tree.decode(reader)? as usize;
        if sym < 256 {
            if out.len() >= max_output_bytes {
                return Err(format!(
                    "decompressed payload exceeded maximum allowed size ({max_output_bytes} bytes)"
                ));
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else {
            let len_idx = sym - 257;
            if len_idx >= LEN_BASE.len() {
                return Err(format!("invalid deflate length symbol {sym}"));
            }
            let extra_len = reader.read_bits(LEN_EXTRA[len_idx])? as usize;
            let match_len = LEN_BASE[len_idx] + extra_len;

            let dist_sym = dist_tree.decode(reader)? as usize;
            if dist_sym >= DIST_BASE.len() {
                return Err(format!("invalid deflate distance symbol {dist_sym}"));
            }
            let extra_dist = reader.read_bits(DIST_EXTRA[dist_sym])? as usize;
            let distance = DIST_BASE[dist_sym] + extra_dist;

            if distance == 0 || distance > out.len() {
                return Err(format!(
                    "invalid deflate back-reference distance {distance} (output len {})",
                    out.len()
                ));
            }
            if out.len().saturating_add(match_len) > max_output_bytes {
                return Err(format!(
                    "decompressed payload exceeded maximum allowed size ({max_output_bytes} bytes)"
                ));
            }

            // Copy byte-by-byte to handle overlapping run-length back-references (distance < match_len).
            for _ in 0..match_len {
                let b = out[out.len() - distance];
                out.push(b);
            }
        }
    }
}

fn decode_dynamic_trees(reader: &mut BitReader<'_>) -> Result<(HuffmanTree, HuffmanTree), String> {
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;

    if hlit > MAX_LCODES {
        return Err(format!("invalid deflate HLIT count {hlit} > {MAX_LCODES}"));
    }
    if hdist > 32 {
        return Err(format!("invalid deflate HDIST count {hdist} > 32"));
    }

    let mut code_len_lengths = [0u8; 19];
    for &idx in CODE_LEN_ORDER.iter().take(hclen) {
        code_len_lengths[idx] = reader.read_bits(3)? as u8;
    }
    let code_len_tree = HuffmanTree::from_lengths(&code_len_lengths)?;

    let total = hlit + hdist;
    let mut lengths = vec![0u8; total];
    let mut i = 0usize;
    while i < total {
        let sym = code_len_tree.decode(reader)?;
        match sym {
            0..=15 => {
                lengths[i] = sym as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err("deflate code-length repeat 16 with no previous length".into());
                }
                let repeat = reader.read_bits(2)? as usize + 3;
                if i + repeat > total {
                    return Err("deflate code-length repeat 16 overflows table".into());
                }
                let prev = lengths[i - 1];
                lengths[i..i + repeat].fill(prev);
                i += repeat;
            }
            17 => {
                let repeat = reader.read_bits(3)? as usize + 3;
                if i + repeat > total {
                    return Err("deflate code-length repeat 17 overflows table".into());
                }
                lengths[i..i + repeat].fill(0);
                i += repeat;
            }
            18 => {
                let repeat = reader.read_bits(7)? as usize + 11;
                if i + repeat > total {
                    return Err("deflate code-length repeat 18 overflows table".into());
                }
                lengths[i..i + repeat].fill(0);
                i += repeat;
            }
            _ => return Err(format!("invalid code-length Huffman symbol {sym}")),
        }
    }

    if lengths[256] == 0 {
        return Err("deflate dynamic block missing end-of-block symbol 256".into());
    }

    let lit_len_tree = HuffmanTree::from_lengths(&lengths[..hlit])?;
    let dist_slice = &lengths[hlit..hlit + hdist.min(MAX_DCODES)];
    let dist_tree = HuffmanTree::from_lengths(dist_slice)?;
    Ok((lit_len_tree, dist_tree))
}

fn inflate_raw_capped_with_consumed(
    input: &[u8],
    max_output_bytes: usize,
) -> Result<(Vec<u8>, usize), String> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::with_capacity(input.len().min(max_output_bytes).min(64 * 1024));

    loop {
        let bfinal = reader.read_bit()?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                // Stored (uncompressed) block
                reader.align_to_byte();
                let len = reader.read_aligned_u16_le()?;
                let nlen = reader.read_aligned_u16_le()?;
                if len != !nlen {
                    return Err("deflate stored block LEN/NLEN mismatch".into());
                }
                let len_usize = len as usize;
                if out.len().saturating_add(len_usize) > max_output_bytes {
                    return Err(format!(
                        "decompressed payload exceeded maximum allowed size ({max_output_bytes} bytes)"
                    ));
                }
                let slice = reader.read_aligned_slice(len_usize)?;
                out.extend_from_slice(slice);
            }
            1 => {
                // Fixed Huffman block
                let lit_len_tree = HuffmanTree::fixed_lit_len();
                let dist_tree = HuffmanTree::fixed_dist();
                decode_huffman_block(&mut reader, &lit_len_tree, &dist_tree, &mut out, max_output_bytes)?;
            }
            2 => {
                // Dynamic Huffman block
                let (lit_len_tree, dist_tree) = decode_dynamic_trees(&mut reader)?;
                decode_huffman_block(&mut reader, &lit_len_tree, &dist_tree, &mut out, max_output_bytes)?;
            }
            _ => return Err(format!("invalid deflate block type {btype}")),
        }
        if bfinal != 0 {
            break;
        }
    }

    reader.align_to_byte();
    Ok((out, reader.byte_pos))
}

/// Pure-Rust IEEE 802.3 CRC-32 (polynomial `0xEDB88320`, used by RFC 1952 gzip).
pub(crate) fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Pure-Rust Adler-32 checksum (used by RFC 1950 zlib).
pub(crate) fn adler32(bytes: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in bytes {
        a = (a + byte as u32) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

/// Inflates a raw RFC 1951 DEFLATE stream while strictly enforcing `max_output_bytes`
/// during decompression (before allocating beyond the cap).
pub fn inflate_raw_capped(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>, String> {
    let (out, _) = inflate_raw_capped_with_consumed(input, max_output_bytes)?;
    Ok(out)
}

/// Decompresses an RFC 1950 zlib-wrapped DEFLATE stream, verifying header checksum,
/// preset-dictionary absence, output size cap, and Adler-32 trailer.
pub fn decompress_zlib_capped(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>, String> {
    if input.len() < 6 {
        return Err("zlib stream too short (minimum 6 bytes)".into());
    }
    let cmf = input[0];
    let flg = input[1];
    if (cmf & 0x0f) != 8 {
        return Err(format!("unsupported zlib compression method {}", cmf & 0x0f));
    }
    if (cmf >> 4) > 7 {
        return Err(format!("invalid zlib window size {}", cmf >> 4));
    }
    if (((cmf as u16) << 8) | (flg as u16)) % 31 != 0 {
        return Err("invalid zlib header checksum".into());
    }
    if (flg & 0x20) != 0 {
        return Err("zlib preset dictionaries (FDICT) are not supported".into());
    }

    let (out, consumed) = inflate_raw_capped_with_consumed(&input[2..], max_output_bytes)?;
    let trailer_start = 2 + consumed;
    if trailer_start + 4 > input.len() {
        return Err("truncated zlib Adler-32 trailer".into());
    }
    let expected_adler = u32::from_be_bytes([
        input[trailer_start],
        input[trailer_start + 1],
        input[trailer_start + 2],
        input[trailer_start + 3],
    ]);
    let actual_adler = adler32(&out);
    if actual_adler != expected_adler {
        return Err(format!(
            "zlib Adler-32 checksum mismatch (expected {expected_adler:#010x}, got {actual_adler:#010x})"
        ));
    }
    Ok(out)
}

/// Decompresses an RFC 1952 gzip stream (supporting FEXTRA, FNAME, FCOMMENT, FHCRC,
/// and concatenated gzip members) while strictly enforcing `max_output_bytes`, CRC32,
/// and ISIZE mod 2^32.
pub fn decompress_gzip_capped(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>, String> {
    if input.len() < 18 {
        return Err("gzip stream too short (minimum 18 bytes)".into());
    }
    let mut total_out = Vec::new();
    let mut member_start = 0usize;

    while member_start < input.len() {
        if member_start + 18 > input.len() {
            return Err("truncated gzip member".into());
        }
        if input[member_start] != 0x1f || input[member_start + 1] != 0x8b {
            return Err(format!(
                "invalid gzip magic bytes ({:#04x} {:#04x})",
                input[member_start],
                input[member_start + 1]
            ));
        }
        if input[member_start + 2] != 8 {
            return Err(format!(
                "unsupported gzip compression method {}",
                input[member_start + 2]
            ));
        }
        let flg = input[member_start + 3];
        if (flg & 0xe0) != 0 {
            return Err(format!("invalid reserved gzip header flags {flg:#04x}"));
        }

        let mut pos = member_start + 10;

        // FEXTRA (bit 2)
        if (flg & 0x04) != 0 {
            if pos + 2 > input.len() {
                return Err("truncated gzip FEXTRA length".into());
            }
            let xlen = u16::from_le_bytes([input[pos], input[pos + 1]]) as usize;
            pos += 2;
            if pos + xlen > input.len() {
                return Err("truncated gzip FEXTRA payload".into());
            }
            pos += xlen;
        }
        // FNAME (bit 3)
        if (flg & 0x08) != 0 {
            let nul = input[pos..]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| "unterminated gzip FNAME field".to_string())?;
            pos += nul + 1;
        }
        // FCOMMENT (bit 4)
        if (flg & 0x10) != 0 {
            let nul = input[pos..]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| "unterminated gzip FCOMMENT field".to_string())?;
            pos += nul + 1;
        }
        // FHCRC (bit 1)
        if (flg & 0x02) != 0 {
            if pos + 2 > input.len() {
                return Err("truncated gzip FHCRC field".into());
            }
            let expected_hcrc = u16::from_le_bytes([input[pos], input[pos + 1]]);
            let actual_hcrc = (crc32_ieee(&input[member_start..pos]) & 0xffff) as u16;
            if actual_hcrc != expected_hcrc {
                return Err(format!(
                    "gzip header CRC16 mismatch (expected {expected_hcrc:#06x}, got {actual_hcrc:#06x})"
                ));
            }
            pos += 2;
        }

        let remaining_cap = max_output_bytes.saturating_sub(total_out.len());
        let (member_out, consumed) = inflate_raw_capped_with_consumed(&input[pos..], remaining_cap)?;
        let trailer = pos + consumed;
        if trailer + 8 > input.len() {
            return Err("truncated gzip trailer (CRC32 + ISIZE)".into());
        }

        let expected_crc = u32::from_le_bytes([
            input[trailer],
            input[trailer + 1],
            input[trailer + 2],
            input[trailer + 3],
        ]);
        let expected_isize = u32::from_le_bytes([
            input[trailer + 4],
            input[trailer + 5],
            input[trailer + 6],
            input[trailer + 7],
        ]);

        let actual_crc = crc32_ieee(&member_out);
        if actual_crc != expected_crc {
            return Err(format!(
                "gzip CRC32 mismatch (expected {expected_crc:#010x}, got {actual_crc:#010x})"
            ));
        }
        let actual_isize = (member_out.len() as u64 & 0xffff_ffff) as u32;
        if actual_isize != expected_isize {
            return Err(format!(
                "gzip ISIZE mismatch (expected {expected_isize}, got {actual_isize})"
            ));
        }

        total_out.extend_from_slice(&member_out);
        member_start = trailer + 8;

        // Only continue if another gzip member immediately follows.
        if member_start < input.len()
            && !(member_start + 2 <= input.len()
                && input[member_start] == 0x1f
                && input[member_start + 1] == 0x8b)
        {
            break;
        }
    }

    Ok(total_out)
}

/// Decodes an HTTP response body according to its `Content-Encoding` header.
/// Supports `gzip`, `x-gzip`, `deflate` (auto-handling both zlib-wrapped and raw RFC 1951
/// streams), and `identity`, with up to 2 comma-separated layers decoded right-to-left.
pub fn decode_content_encoding(
    body: &[u8],
    content_encoding_header: Option<&str>,
    max_output_bytes: usize,
) -> Result<Vec<u8>, String> {
    let Some(hdr) = content_encoding_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        if body.len() > max_output_bytes {
            return Err(format!(
                "HTTP response body exceeded maximum allowed size ({max_output_bytes} bytes)"
            ));
        }
        return Ok(body.to_vec());
    };

    let layers: Vec<String> = hdr
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    if layers.is_empty() {
        if body.len() > max_output_bytes {
            return Err(format!(
                "HTTP response body exceeded maximum allowed size ({max_output_bytes} bytes)"
            ));
        }
        return Ok(body.to_vec());
    }
    if layers.len() > 2 {
        return Err(format!(
            "refusing Content-Encoding with {} layers (maximum 2 allowed)",
            layers.len()
        ));
    }

    let mut cur = body.to_vec();
    for enc in layers.iter().rev() {
        cur = match enc.as_str() {
            "identity" => {
                if cur.len() > max_output_bytes {
                    return Err(format!(
                        "HTTP response body exceeded maximum allowed size ({max_output_bytes} bytes)"
                    ));
                }
                cur
            }
            "gzip" | "x-gzip" => decompress_gzip_capped(&cur, max_output_bytes)?,
            "deflate" => match decompress_zlib_capped(&cur, max_output_bytes) {
                Ok(v) => v,
                Err(zlib_err) => {
                    if zlib_err.contains("exceeded maximum allowed size") {
                        return Err(zlib_err);
                    }
                    inflate_raw_capped(&cur, max_output_bytes).map_err(|raw_err| {
                        format!(
                            "failed to decode deflate body (zlib: {zlib_err}; raw deflate: {raw_err})"
                        )
                    })?
                }
            },
            other => return Err(format!("unsupported Content-Encoding '{other}'")),
        };
    }
    Ok(cur)
}

/// Parses an RFC 9110 `Retry-After` header value — either non-negative delta-seconds
/// (e.g. `"120"`) or an HTTP-date (IMF-fixdate `Sun, 06 Nov 1994 08:49:37 GMT`,
/// RFC 850, or ANSI C `asctime`) — into a bounded millisecond delay (`<= max_ms`).
pub fn parse_retry_after_ms(header_val: &str, now_epoch_secs: i64, max_ms: u64) -> Option<u64> {
    let trimmed = header_val.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Delta-seconds (RFC 9110 §10.2.3)
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed.parse::<u64>().ok()?;
        return Some(secs.saturating_mul(1_000).min(max_ms));
    }

    // 2. HTTP-date (IMF-fixdate / RFC 850 / asctime)
    let target_secs = parse_http_date_epoch_secs(trimmed)?;
    let delta = target_secs.saturating_sub(now_epoch_secs);
    if delta <= 0 {
        Some(0)
    } else {
        Some((delta as u64).saturating_mul(1_000).min(max_ms))
    }
}

fn parse_month_abbr(raw: &str) -> Option<u32> {
    match raw.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let s: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || h > 23 || m > 59 || s > 60 {
        return None;
    }
    Some((h, m, s.min(59)))
}

/// Howard Hinnant's civil-to-days and days-to-civil roundtrip validation.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 {
        month as u64 - 3
    } else {
        month as u64 + 9
    };
    let doy = (153 * mp + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn ymd_hms_to_epoch(year: i32, month: u32, day: u32, h: u32, m: u32, s: u32) -> Option<i64> {
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let (ry, rm, rd) = civil_from_days(days);
    if ry != year || rm != month || rd != day {
        return None;
    }
    days.checked_mul(86_400)?
        .checked_add((h as i64) * 3_600 + (m as i64) * 60 + (s as i64))
}

fn parse_http_date_epoch_secs(raw: &str) -> Option<i64> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    if tokens.len() == 6 && tokens[0].ends_with(',') && tokens[5].eq_ignore_ascii_case("GMT") {
        // IMF-fixdate: "Sun, 06 Nov 1994 08:49:37 GMT"
        let day: u32 = tokens[1].parse().ok()?;
        let month = parse_month_abbr(tokens[2])?;
        let year: i32 = tokens[3].parse().ok()?;
        let (h, m, s) = parse_hms(tokens[4])?;
        return ymd_hms_to_epoch(year, month, day, h, m, s);
    }
    if tokens.len() == 4 && tokens[0].ends_with(',') && tokens[3].eq_ignore_ascii_case("GMT") {
        // RFC 850 obsolete: "Sunday, 06-Nov-94 08:49:37 GMT"
        let mut dparts = tokens[1].split('-');
        let day: u32 = dparts.next()?.parse().ok()?;
        let month = parse_month_abbr(dparts.next()?)?;
        let yy: i32 = dparts.next()?.parse().ok()?;
        if dparts.next().is_some() {
            return None;
        }
        let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
        let (h, m, s) = parse_hms(tokens[2])?;
        return ymd_hms_to_epoch(year, month, day, h, m, s);
    }
    if tokens.len() == 5 && !tokens[0].ends_with(',') {
        // ANSI C asctime: "Sun Nov  6 08:49:37 1994"
        let month = parse_month_abbr(tokens[1])?;
        let day: u32 = tokens[2].parse().ok()?;
        let (h, m, s) = parse_hms(tokens[3])?;
        let year: i32 = tokens[4].parse().ok()?;
        return ymd_hms_to_epoch(year, month, day, h, m, s);
    }
    None
}

/// Pure-Rust stored-block gzip encoder (used in unit tests to build genuine gzip payloads).
#[cfg(test)]
pub(crate) fn gzip_encode_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    // Standard 10-byte RFC 1952 header
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
    // Emit stored deflate blocks (max 65535 bytes per block)
    if data.is_empty() {
        out.push(0x01); // BFINAL=1, BTYPE=00
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        let chunks: Vec<&[u8]> = data.chunks(65_535).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let bfinal = if idx + 1 == chunks.len() { 0x01 } else { 0x00 };
            out.push(bfinal);
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    let crc = crc32_ieee(data);
    let isize_val = (data.len() as u64 & 0xffff_ffff) as u32;
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&isize_val.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed Huffman (BTYPE=01) raw deflate for b"hello fixed huffman world! hello fixed huffman!"
    const FIXED_RAW: &[u8] = &[
        203, 72, 205, 201, 201, 87, 72, 203, 172, 72, 77, 81, 200, 40, 77, 75, 203, 77, 204, 83,
        40, 207, 47, 202, 73, 81, 84, 200, 192, 148, 82, 4, 0,
    ];

    // Dynamic Huffman (BTYPE=10) gzip for (b"Lattice Zero-Script Automation Runtime HTTP Codec Test! " * 20) + ASCII 32..127
    const DYN_GZ: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 237, 203, 231, 2, 129, 64, 0, 0, 224, 87, 57, 123, 102,
        239, 77, 182, 16, 178, 50, 147, 195, 161, 46, 117, 217, 60, 187, 71, 240, 2, 125, 255, 63,
        70, 32, 4, 137, 16, 240, 80, 197, 212, 64, 84, 145, 66, 64, 81, 39, 88, 18, 8, 194, 50,
        232, 235, 50, 65, 18, 4, 117, 142, 99, 1, 141, 183, 80, 4, 28, 212, 136, 9, 48, 198, 51,
        158, 241, 140, 247, 231, 1, 147, 217, 98, 181, 217, 29, 78, 151, 219, 227, 165, 124, 254,
        64, 48, 20, 142, 68, 99, 241, 68, 50, 149, 206, 100, 115, 249, 66, 177, 68, 151, 43, 213,
        90, 189, 209, 108, 49, 237, 78, 151, 237, 245, 7, 220, 112, 52, 158, 76, 249, 217, 124,
        177, 92, 173, 133, 141, 184, 133, 187, 253, 1, 29, 79, 103, 73, 198, 202, 69, 213, 136,
        126, 189, 221, 31, 207, 215, 251, 243, 253, 1, 3, 108, 144, 120, 191, 4, 0, 0,
    ];

    // Dynamic Huffman (BTYPE=10) zlib for the exact same payload
    const DYN_ZL: &[u8] = &[
        120, 218, 237, 203, 231, 2, 129, 64, 0, 0, 224, 87, 57, 123, 102, 239, 77, 182, 16, 178,
        50, 147, 195, 161, 46, 117, 217, 60, 187, 71, 240, 2, 125, 255, 63, 70, 32, 4, 137, 16,
        240, 80, 197, 212, 64, 84, 145, 66, 64, 81, 39, 88, 18, 8, 194, 50, 232, 235, 50, 65, 18,
        4, 117, 142, 99, 1, 141, 183, 80, 4, 28, 212, 136, 9, 48, 198, 51, 158, 241, 140, 247, 231,
        1, 147, 217, 98, 181, 217, 29, 78, 151, 219, 227, 165, 124, 254, 64, 48, 20, 142, 68, 99,
        241, 68, 50, 149, 206, 100, 115, 249, 66, 177, 68, 151, 43, 213, 90, 189, 209, 108, 49,
        237, 78, 151, 237, 245, 7, 220, 112, 52, 158, 76, 249, 217, 124, 177, 92, 173, 133, 141,
        184, 133, 187, 253, 1, 29, 79, 103, 73, 198, 202, 69, 213, 136, 126, 189, 221, 31, 207,
        215, 251, 243, 253, 1, 44, 11, 169, 81,
    ];

    // 289-byte gzip bomb that expands to 256 KiB of zero bytes
    const BOMB_GZ: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 237, 193, 49, 1, 0, 0, 0, 194, 160, 245, 79, 237, 109,
        7, 160, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 222, 0, 34, 234, 14, 226, 0, 0, 4, 0,
    ];

    fn expected_dyn_payload() -> Vec<u8> {
        let mut v = Vec::new();
        for _ in 0..20 {
            v.extend_from_slice(b"Lattice Zero-Script Automation Runtime HTTP Codec Test! ");
        }
        v.extend(32u8..127u8);
        v
    }

    #[test]
    fn stored_fixed_and_dynamic_huffman_decompress_correctly() {
        // 1. Stored block (via gzip wrapper and raw deflate)
        let stored_msg = b"stored block test payload 0123456789";
        let gz_stored = gzip_encode_stored(stored_msg);
        assert_eq!(
            decompress_gzip_capped(&gz_stored, DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            stored_msg
        );

        // 2. Fixed Huffman raw deflate
        let fixed = inflate_raw_capped(FIXED_RAW, DEFAULT_MAX_OUTPUT_BYTES).unwrap();
        assert_eq!(fixed, b"hello fixed huffman world! hello fixed huffman!");

        // 3. Dynamic Huffman gzip + zlib
        let expected = expected_dyn_payload();
        assert_eq!(
            decompress_gzip_capped(DYN_GZ, DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            expected
        );
        assert_eq!(
            decompress_zlib_capped(DYN_ZL, DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            expected
        );

        // 4. Content-Encoding negotiation (gzip, x-gzip, deflate-zlib, deflate-raw, identity, 2-layer)
        assert_eq!(
            decode_content_encoding(DYN_GZ, Some("gzip"), DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            expected
        );
        assert_eq!(
            decode_content_encoding(DYN_GZ, Some("x-gzip"), DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            expected
        );
        assert_eq!(
            decode_content_encoding(DYN_ZL, Some("deflate"), DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            expected
        );
        assert_eq!(
            decode_content_encoding(FIXED_RAW, Some("deflate"), DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            b"hello fixed huffman world! hello fixed huffman!"
        );
        assert_eq!(
            decode_content_encoding(b"plain", Some("identity"), DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            b"plain"
        );
        let double_gz = gzip_encode_stored(DYN_GZ);
        assert_eq!(
            decode_content_encoding(&double_gz, Some("gzip, gzip"), DEFAULT_MAX_OUTPUT_BYTES)
                .unwrap(),
            expected
        );
        assert!(
            decode_content_encoding(&double_gz, Some("gzip, gzip, gzip"), DEFAULT_MAX_OUTPUT_BYTES)
                .is_err()
        );
    }

    #[test]
    fn gzip_optional_header_flags_and_integrity_checks() {
        // Construct a gzip with FEXTRA + FNAME + FCOMMENT + FHCRC
        let payload = b"header-flags-ok";
        let mut gz = Vec::new();
        let flg = 0x04 | 0x08 | 0x10 | 0x02; // FEXTRA | FNAME | FCOMMENT | FHCRC
        gz.extend_from_slice(&[0x1f, 0x8b, 8, flg, 0, 0, 0, 0, 0, 3]);
        // FEXTRA: 4 bytes
        gz.extend_from_slice(&4u16.to_le_bytes());
        gz.extend_from_slice(b"ABCD");
        // FNAME
        gz.extend_from_slice(b"data.json\0");
        // FCOMMENT
        gz.extend_from_slice(b"lattice test\0");
        // FHCRC
        let hcrc = (crc32_ieee(&gz) & 0xffff) as u16;
        gz.extend_from_slice(&hcrc.to_le_bytes());
        // Stored deflate block
        gz.push(0x01);
        let len = payload.len() as u16;
        gz.extend_from_slice(&len.to_le_bytes());
        gz.extend_from_slice(&(!len).to_le_bytes());
        gz.extend_from_slice(payload);
        // Trailer
        gz.extend_from_slice(&crc32_ieee(payload).to_le_bytes());
        gz.extend_from_slice(&(payload.len() as u32).to_le_bytes());

        assert_eq!(
            decompress_gzip_capped(&gz, DEFAULT_MAX_OUTPUT_BYTES).unwrap(),
            payload
        );

        // Corrupt CRC32 -> MUST reject
        let mut bad_crc = gz.clone();
        let last_crc_idx = bad_crc.len() - 5;
        bad_crc[last_crc_idx] ^= 0x01;
        let err = decompress_gzip_capped(&bad_crc, DEFAULT_MAX_OUTPUT_BYTES).unwrap_err();
        assert!(err.contains("CRC32 mismatch"), "got: {err}");

        // Corrupt ISIZE -> MUST reject
        let mut bad_isize = gz.clone();
        let last_idx = bad_isize.len() - 1;
        bad_isize[last_idx] ^= 0x01;
        let err = decompress_gzip_capped(&bad_isize, DEFAULT_MAX_OUTPUT_BYTES).unwrap_err();
        assert!(err.contains("ISIZE mismatch"), "got: {err}");

        // Corrupt magic -> MUST reject
        let mut bad_magic = gz.clone();
        bad_magic[0] = 0x00;
        assert!(decompress_gzip_capped(&bad_magic, DEFAULT_MAX_OUTPUT_BYTES).is_err());

        // Corrupt zlib Adler-32 -> MUST reject
        let mut bad_adler = DYN_ZL.to_vec();
        let last = bad_adler.len() - 1;
        bad_adler[last] ^= 0xff;
        let err = decompress_zlib_capped(&bad_adler, DEFAULT_MAX_OUTPUT_BYTES).unwrap_err();
        assert!(err.contains("Adler-32"), "got: {err}");
    }

    #[test]
    fn gzip_bomb_is_rejected_at_cap_before_allocating() {
        // 289-byte compressed stream expands to 262,144 bytes; cap at 8,192 bytes!
        let err = decompress_gzip_capped(BOMB_GZ, 8 * 1024).unwrap_err();
        assert!(
            err.contains("exceeded maximum allowed size"),
            "expected cap error, got: {err}"
        );
        // When cap is >= 256 KiB, it succeeds cleanly
        let ok = decompress_gzip_capped(BOMB_GZ, 256 * 1024).unwrap();
        assert_eq!(ok.len(), 256 * 1024);
        assert!(ok.iter().all(|&b| b == 0));
    }

    #[test]
    fn parse_retry_after_delta_and_http_date() {
        // Delta-seconds
        assert_eq!(parse_retry_after_ms("0", 1_700_000_000, 60_000), Some(0));
        assert_eq!(
            parse_retry_after_ms("12", 1_700_000_000, 60_000),
            Some(12_000)
        );
        assert_eq!(
            parse_retry_after_ms("120", 1_700_000_000, 30_000),
            Some(30_000)
        );

        // IMF-fixdate: Sun, 06 Nov 1994 08:49:37 GMT == epoch 784111777
        let target_epoch = 784_111_777i64;
        assert_eq!(
            parse_retry_after_ms(
                "Sun, 06 Nov 1994 08:49:37 GMT",
                target_epoch - 15,
                60_000
            ),
            Some(15_000)
        );
        // Capped at max_ms
        assert_eq!(
            parse_retry_after_ms(
                "Sun, 06 Nov 1994 08:49:37 GMT",
                target_epoch - 120,
                30_000
            ),
            Some(30_000)
        );
        // Past date -> 0ms
        assert_eq!(
            parse_retry_after_ms(
                "Sun, 06 Nov 1994 08:49:37 GMT",
                target_epoch + 10,
                60_000
            ),
            Some(0)
        );
        // Invalid calendar date (Feb 30) -> None
        assert_eq!(
            parse_retry_after_ms("Sun, 30 Feb 1994 08:49:37 GMT", target_epoch, 60_000),
            None
        );
        assert_eq!(parse_retry_after_ms("not-a-date", target_epoch, 60_000), None);
    }
}
