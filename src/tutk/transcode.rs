//! TUTK/IOTC datagram obfuscation.
//!
//! Every UDP datagram in the IOTC layer (discovery, session, data, keepalive)
//! is passed through this fixed transform. It is not encryption: the key is
//! public. The C/Go implementations call it `TransCodePartial` and
//! `TransCodeBlob`; we keep those names so the wire format is easy to compare.

/// Static string from TUTK's datagram transform. Required for every IOTC
/// datagram; it is built in and not configurable.
const KEY: &[u8; 32] = b"Charlie is the designer of P2P!!";

/// Apply the 16-byte-block transform to `src`.
///
/// Blocks are processed independently; the remaining tail (0..15 bytes) is
/// XOR-ed and permuted with the same 16-byte key.
///
/// # Panics
/// This function does not panic for any input; the internal block indexes are
/// guarded by the loop bounds.
#[must_use]
pub fn transcode_partial(src: &[u8]) -> Vec<u8> {
    let mut dst = vec![0u8; src.len()];
    let mut tmp = vec![0u8; src.len()];
    let mut offset = 0usize;
    let mut left = src.len();

    while left >= 16 {
        for i in (0..16).step_by(4) {
            let x = u32::from_le_bytes([
                src[offset + i],
                src[offset + i + 1],
                src[offset + i + 2],
                src[offset + i + 3],
            ]);
            tmp[offset + i..offset + i + 4].copy_from_slice(
                &x.rotate_right(u32::try_from(i).expect("block offset fits in u32") + 1)
                    .to_le_bytes(),
            );
        }

        for i in 0..16 {
            dst[offset + i] = tmp[offset + i] ^ KEY[i];
        }

        swap16_in_place(&mut tmp[offset..offset + 16], &dst[offset..offset + 16]);

        for i in (0..16).step_by(4) {
            let x = u32::from_le_bytes([
                tmp[offset + i],
                tmp[offset + i + 1],
                tmp[offset + i + 2],
                tmp[offset + i + 3],
            ]);
            dst[offset + i..offset + i + 4].copy_from_slice(
                &x.rotate_right(u32::try_from(i).expect("block offset fits in u32") + 3)
                    .to_le_bytes(),
            );
        }

        offset += 16;
        left -= 16;
    }

    for i in 0..left {
        tmp[offset + i] = src[offset + i] ^ KEY[i];
    }
    swap_tail(&mut dst[offset..offset + left], &tmp[offset..offset + left]);

    dst
}

/// Reverse of [`transcode_partial`].
///
/// # Panics
/// This function does not panic for any input; the internal block indexes are
/// guarded by the loop bounds.
#[must_use]
pub fn reverse_transcode_partial(src: &[u8]) -> Vec<u8> {
    let mut dst = vec![0u8; src.len()];
    let mut tmp = vec![0u8; src.len()];
    let mut offset = 0usize;
    let mut left = src.len();

    while left >= 16 {
        for i in (0..16).step_by(4) {
            let x = u32::from_le_bytes([
                src[offset + i],
                src[offset + i + 1],
                src[offset + i + 2],
                src[offset + i + 3],
            ]);
            tmp[offset + i..offset + i + 4].copy_from_slice(
                &x.rotate_left(u32::try_from(i).expect("block offset fits in u32") + 3)
                    .to_le_bytes(),
            );
        }

        swap16_in_place(&mut dst[offset..offset + 16], &tmp[offset..offset + 16]);

        for i in 0..16 {
            tmp[offset + i] = dst[offset + i] ^ KEY[i];
        }

        for i in (0..16).step_by(4) {
            let x = u32::from_le_bytes([
                tmp[offset + i],
                tmp[offset + i + 1],
                tmp[offset + i + 2],
                tmp[offset + i + 3],
            ]);
            dst[offset + i..offset + i + 4].copy_from_slice(
                &x.rotate_left(u32::try_from(i).expect("block offset fits in u32") + 1)
                    .to_le_bytes(),
            );
        }

        offset += 16;
        left -= 16;
    }

    swap_tail(&mut tmp[offset..offset + left], &src[offset..offset + left]);
    for i in 0..left {
        dst[offset + i] = tmp[offset + i] ^ KEY[i];
    }

    dst
}

/// Encode a complete IOTC datagram.
///
/// The third byte of the *plaintext* header selects partial encryption: when
/// bit 0 is set only the first 64 bytes are transformed and the rest of the
/// payload is copied verbatim. This is how TUTK keeps large media datagrams
/// cheap while still obfuscating headers.
#[must_use]
pub fn transcode_blob(src: &[u8]) -> Vec<u8> {
    if src.len() < 16 {
        return transcode_partial(src);
    }

    let mut dst = vec![0u8; src.len()];
    dst[..16].copy_from_slice(&transcode_partial(&src[..16]));

    if src.len() > 16 {
        let remaining = src.len() - 16;
        if src[3] & 1 != 0 {
            let n = remaining.min(48);
            dst[16..16 + n].copy_from_slice(&transcode_partial(&src[16..16 + n]));
            dst[16 + n..].copy_from_slice(&src[16 + n..]);
        } else {
            dst[16..].copy_from_slice(&transcode_partial(&src[16..]));
        }
    }

    dst
}

/// Decode a complete IOTC datagram.
#[must_use]
pub fn reverse_transcode_blob(src: &[u8]) -> Vec<u8> {
    if src.len() < 16 {
        return reverse_transcode_partial(src);
    }

    let mut dst = vec![0u8; src.len()];
    dst[..16].copy_from_slice(&reverse_transcode_partial(&src[..16]));

    if src.len() > 16 {
        let remaining = src.len() - 16;
        if dst[3] & 1 != 0 {
            let n = remaining.min(48);
            dst[16..16 + n].copy_from_slice(&reverse_transcode_partial(&src[16..16 + n]));
            dst[16 + n..].copy_from_slice(&src[16 + n..]);
        } else {
            dst[16..].copy_from_slice(&reverse_transcode_partial(&src[16..]));
        }
    }

    dst
}

/// The 16-byte permutation used by the block transform.
fn swap16_in_place(dst: &mut [u8], src: &[u8]) {
    debug_assert_eq!(dst.len(), 16);
    debug_assert_eq!(src.len(), 16);
    let s = [
        src[11], src[9], src[8], src[15], src[13], src[10], src[12], src[14], src[2], src[1],
        src[5], src[0], src[6], src[4], src[7], src[3],
    ];
    dst.copy_from_slice(&s);
}

/// The tail permutation. Only lengths 2, 4 and 8 are permuted; all other
/// lengths are a straight copy, matching the TUTK protocol.
fn swap_tail(dst: &mut [u8], src: &[u8]) {
    match src.len() {
        2 => {
            dst[0] = src[1];
            dst[1] = src[0];
        }
        4 => {
            dst[0] = src[2];
            dst[1] = src[3];
            dst[2] = src[0];
            dst[3] = src[1];
        }
        8 => {
            dst[0] = src[7];
            dst[1] = src[4];
            dst[2] = src[3];
            dst[3] = src[2];
            dst[4] = src[1];
            dst[5] = src[6];
            dst[6] = src[5];
            dst[7] = src[0];
        }
        _ => dst.copy_from_slice(src),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_partial() {
        for len in 0..=96 {
            let src: Vec<u8> = (0..len)
                .map(|i| u8::try_from((i * 37 + 11) & 0xff).unwrap())
                .collect();
            let enc = transcode_partial(&src);
            let dec = reverse_transcode_partial(&enc);
            assert_eq!(dec, src, "partial len {len}");
            assert_eq!(enc.len(), src.len());
        }
    }

    #[test]
    fn round_trip_blob() {
        for len in 0..=256 {
            let mut src: Vec<u8> = (0..len)
                .map(|i| u8::try_from((i * 73 + 5) & 0xff).unwrap())
                .collect();
            if len >= 4 {
                src[3] = u8::try_from(len & 0xff).unwrap() & 1; // exercise both full and partial paths
            }
            let enc = transcode_blob(&src);
            let dec = reverse_transcode_blob(&enc);
            assert_eq!(dec, src, "blob len {len}");
        }
    }

    fn seq(n: usize) -> Vec<u8> {
        (0..n).map(|i| u8::try_from(i).unwrap()).collect()
    }

    #[test]
    fn known_vectors_from_go_reference() {
        // Generated with the Go implementation in go2rtc (pkg/tutk/crypto.go).
        assert_eq!(
            hex::encode(transcode_partial(&seq(16))),
            "debe8d014a30803a2d6b181c00e6ba88"
        );
        assert_eq!(
            hex::encode(transcode_partial(&seq(68))),
            "debe8d014a30803a2d6b181c00e6ba88dfbf8c115b30813b2c7b191d01f7ba89dcbcaf01\
             6a3282380f6b1a1e02c6b88addbdae117b3283390e7b1b1f03d7b88b23310329"
                .replace(' ', "")
        );

        let mut full = seq(68);
        full[3] = 2;
        assert_eq!(
            hex::encode(transcode_blob(&full)),
            "debe8d014a30803a2d6b180c00e6ba88dfbf8c115b30813b2c7b191d01f7ba89dcbcaf01\
             6a3282380f6b1a1e02c6b88addbdae117b3283390e7b1b1f03d7b88b23310329"
                .replace(' ', "")
        );

        let mut partial = seq(68);
        partial[3] = 3;
        assert_eq!(
            hex::encode(transcode_blob(&partial)),
            "debe8d014a30803a2d6b181c00e6ba88dfbf8c115b30813b2c7b191d01f7ba89dcbcaf01\
             6a3282380f6b1a1e02c6b88addbdae117b3283390e7b1b1f03d7b88b40414243"
                .replace(' ', "")
        );

        // Round-trip both paths.
        assert_eq!(reverse_transcode_blob(&transcode_blob(&full)), full);
        assert_eq!(reverse_transcode_blob(&transcode_blob(&partial)), partial);
    }
}
