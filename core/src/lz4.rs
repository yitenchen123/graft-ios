//! Raw LZ4 block decompression (written from the block format, no LZ4 code).
//!
//! A real Android `system.erofs` is almost entirely `z_erofs`-compressed, and
//! `z_erofs` stores each physical cluster as one *raw* LZ4 block (no frame
//! header, no magic, no checksum). Two properties of the on-disk form matter
//! and are the reason this is not a plain "LZ4_decompress_safe":
//!
//! 1. **Zero padding.** `mkfs.erofs` pads the tail of the physical cluster
//!    with zeroes up to the block boundary (`lz4_0padding` incompat feature),
//!    and may also leave leading zeroes in the buffer. Decoding the padding
//!    as data would produce a bogus `offset == 0` match, so the decoder stops
//!    as soon as the requested number of output bytes exists and skips leading
//!    zeroes before the first token.
//! 2. **Exact output size.** The caller knows exactly how many logical bytes
//!    the cluster covers, so a sequence that would overshoot the end is
//!    clamped instead of rejected.

/// Failure modes of the raw block decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lz4Error {
    /// The input ran out before the requested output was produced.
    Truncated,
    /// A match referenced bytes before the start of the output (or offset 0).
    BadOffset,
}

/// Number of leading zero bytes, i.e. where the compressed stream really
/// starts inside a padded physical cluster buffer.
pub fn input_margin(src: &[u8]) -> usize {
    src.iter().take_while(|&&b| b == 0).count()
}

/// Decode one raw LZ4 block from `src` into `dst`, producing exactly `need`
/// bytes (clamped to `dst.len()`).
///
/// Returns the number of bytes written. Decoding stops as soon as `need`
/// bytes exist, so trailing padding in `src` is never interpreted.
pub fn decompress_into(src: &[u8], dst: &mut [u8], need: usize) -> Result<usize, Lz4Error> {
    let need = need.min(dst.len());
    let mut ip = 0usize;
    let mut op = 0usize;
    while op < need {
        if ip >= src.len() {
            return Err(Lz4Error::Truncated);
        }
        let token = src[ip];
        ip += 1;

        // Literal run: high nibble, 15 means "keep adding bytes".
        let mut lit = (token >> 4) as usize;
        if lit == 15 {
            loop {
                if ip >= src.len() {
                    return Err(Lz4Error::Truncated);
                }
                let b = src[ip];
                ip += 1;
                lit += b as usize;
                if b != 255 {
                    break;
                }
            }
        }
        if ip + lit > src.len() {
            return Err(Lz4Error::Truncated);
        }
        let take = lit.min(need - op);
        dst[op..op + take].copy_from_slice(&src[ip..ip + take]);
        ip += lit;
        op += take;
        if op >= need {
            // The block ended on a literal run; anything left is padding.
            break;
        }

        // Match: 2-byte little-endian back offset, then the low nibble + 4.
        if ip + 2 > src.len() {
            return Err(Lz4Error::Truncated);
        }
        let offset = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > op {
            return Err(Lz4Error::BadOffset);
        }
        let mut mlen = ((token & 15) as usize) + 4;
        if token & 15 == 15 {
            loop {
                if ip >= src.len() {
                    return Err(Lz4Error::Truncated);
                }
                let b = src[ip];
                ip += 1;
                mlen += b as usize;
                if b != 255 {
                    break;
                }
            }
        }
        let mlen = mlen.min(need - op);
        // Byte-wise copy: matches may overlap the region being written.
        let mut from = op - offset;
        for _ in 0..mlen {
            dst[op] = dst[from];
            op += 1;
            from += 1;
        }
    }
    Ok(op)
}

/// Convenience wrapper: decode exactly `need` bytes into a fresh buffer.
pub fn decompress(src: &[u8], need: usize) -> Result<Vec<u8>, Lz4Error> {
    let mut out = vec![0u8; need];
    let n = decompress_into(src, &mut out, need)?;
    out.truncate(n);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_only() {
        // token 0x50 => 5 literals, no match
        let src = [0x50, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(decompress(&src, 5).unwrap(), b"hello");
    }

    #[test]
    fn literal_then_match() {
        // 4 literals "abcd", then offset 4 / length 8 => "abcdabcdabcd"
        let src = [0x44u8, b'a', b'b', b'c', b'd', 0x04, 0x00];
        assert_eq!(decompress(&src, 12).unwrap(), b"abcdabcdabcd");
    }

    #[test]
    fn extended_literal_and_match_lengths() {
        // 15 + 1 literals, then a 15 + 4 + 1 byte match at offset 1.
        let mut src = vec![0xFFu8];
        src.push(1); // literal length extension: 15 + 1 = 16
        src.extend_from_slice(&[0xAB; 16]);
        src.extend_from_slice(&[0x01, 0x00]); // offset 1
        src.push(1); // match length extension: 15 + 4 + 1 = 20
        let out = decompress(&src, 36).unwrap();
        assert_eq!(out.len(), 36);
        assert!(out[..16].iter().all(|&b| b == 0xAB));
        assert!(out[16..].iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn overlapping_match_repeats() {
        // 1 literal 'z', then offset 1 / length 9 => ten 'z'.
        let src = [0x1Au8, b'z', 0x01, 0x00];
        assert_eq!(decompress(&src, 10).unwrap(), b"zzzzzzzzzz");
    }

    #[test]
    fn trailing_zero_padding_is_not_decoded() {
        let mut src = vec![0x50u8, b'h', b'e', b'l', b'l', b'o'];
        src.extend_from_slice(&[0u8; 64]);
        assert_eq!(decompress(&src, 5).unwrap(), b"hello");
    }

    #[test]
    fn leading_zero_padding_is_skipped_by_input_margin() {
        let mut src = vec![0u8; 8];
        src.extend_from_slice(&[0x50, b'h', b'e', b'l', b'l', b'o']);
        let m = input_margin(&src);
        assert_eq!(m, 8);
        assert_eq!(decompress(&src[m..], 5).unwrap(), b"hello");
    }

    #[test]
    fn rejects_bad_offsets_and_truncation() {
        assert_eq!(decompress(&[0x10, b'a', 0x00, 0x00], 5), Err(Lz4Error::BadOffset));
        assert_eq!(decompress(&[0x10, b'a', 0x09, 0x00], 5), Err(Lz4Error::BadOffset));
        assert_eq!(decompress(&[0x50, b'h'], 5), Err(Lz4Error::Truncated));
        assert_eq!(decompress(&[], 1), Err(Lz4Error::Truncated));
        assert_eq!(decompress(&[0x1A, b'z'], 10), Err(Lz4Error::Truncated));
    }

    #[test]
    fn zero_length_request_is_a_noop() {
        assert_eq!(decompress(&[], 0).unwrap(), Vec::<u8>::new());
    }
}
