//! Picture size from a keyframe's sequence parameter set.
//!
//! The robot has no `IOCtrl` that reports the geometry it is encoding: the
//! quality reply names a channel and a bitrate, and the resolution getters the
//! SDK defines go unanswered. The size is only stated in the SPS the robot puts
//! in front of every keyframe, so that is where it is read from.

/// Width and height in luma samples, from the first SPS of a keyframe.
///
/// `codec` is the frame-info trailer's codec id, and only the two the robot
/// encodes are understood.
#[must_use]
pub fn dimensions(codec: u8, keyframe: &[u8]) -> Option<(u32, u32)> {
    match codec {
        0x50 => {
            // The two-byte HEVC NAL header holds the type in bits 1..7.
            let nal = find_nal(keyframe, |first| (first >> 1) & 0x3f == 33)?;
            hevc(&mut Bits::new(&rbsp(nal.get(2..)?)))
        }
        0x4e => {
            let nal = find_nal(keyframe, |first| first & 0x1f == 7)?;
            h264(&mut Bits::new(&rbsp(nal.get(1..)?)))
        }
        _ => None,
    }
}

/// `pic_width_in_luma_samples` and `pic_height_in_luma_samples`, less the
/// conformance window, from an HEVC `seq_parameter_set_rbsp`.
fn hevc(b: &mut Bits) -> Option<(u32, u32)> {
    b.skip(4)?; // sps_video_parameter_set_id
    let sub_layers = b.bits(3)?; // sps_max_sub_layers_minus1
    b.skip(1)?; // sps_temporal_id_nesting_flag
    profile_tier_level(b, sub_layers)?;
    b.ue()?; // sps_seq_parameter_set_id
    let chroma = b.ue()?;
    if chroma == 3 {
        b.skip(1)?; // separate_colour_plane_flag
    }
    let width = b.ue()?;
    let height = b.ue()?;
    if b.bit()? == 0 {
        return Some((width, height));
    }
    let (sub_width, sub_height) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (left, right) = (b.ue()?, b.ue()?);
    let (top, bottom) = (b.ue()?, b.ue()?);
    Some((
        width.checked_sub(left.checked_add(right)?.checked_mul(sub_width)?)?,
        height.checked_sub(top.checked_add(bottom)?.checked_mul(sub_height)?)?,
    ))
}

/// The fixed 96 bits of a `profile_tier_level`, plus one block per sub-layer
/// that announces itself. Nothing in it is needed; it only has to be stepped
/// over to reach the picture size.
fn profile_tier_level(b: &mut Bits, sub_layers: u32) -> Option<()> {
    b.skip(96)?;
    let mut profiles = 0u32;
    let mut levels = 0u32;
    for i in 0..sub_layers {
        profiles |= b.bit()? << i;
        levels |= b.bit()? << i;
    }
    if sub_layers > 0 {
        b.skip(2 * (8 - sub_layers))?; // reserved_zero_2bits
    }
    for i in 0..sub_layers {
        if profiles >> i & 1 == 1 {
            b.skip(88)?;
        }
        if levels >> i & 1 == 1 {
            b.skip(8)?;
        }
    }
    Some(())
}

/// The picture size from an H.264 `seq_parameter_set_rbsp`, in luma samples.
fn h264(b: &mut Bits) -> Option<(u32, u32)> {
    let profile = b.bits(8)?;
    b.skip(16)?; // constraint flags, reserved bits, level_idc
    b.ue()?; // seq_parameter_set_id
    let mut chroma = 1;
    // The profiles that carry a chroma format and scaling matrices.
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma = b.ue()?;
        if chroma == 3 && b.bit()? == 1 {
            // separate_colour_plane_flag makes ChromaArrayType 0, which is what
            // the cropping units below are derived from.
            chroma = 0;
        }
        b.ue()?; // bit_depth_luma_minus8
        b.ue()?; // bit_depth_chroma_minus8
        b.skip(1)?; // qpprime_y_zero_transform_bypass_flag
        if b.bit()? == 1 {
            let lists = if chroma == 3 { 12 } else { 8 };
            for i in 0..lists {
                if b.bit()? == 1 {
                    skip_scaling_list(b, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            b.skip(1)?; // delta_pic_order_always_zero_flag
            b.se()?; // offset_for_non_ref_pic
            b.se()?; // offset_for_top_to_bottom_field
            for _ in 0..b.ue()? {
                b.se()?; // offset_for_ref_frame
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.skip(1)?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = b.ue()?.checked_add(1)?;
    let height_units = b.ue()?.checked_add(1)?;
    let frame_only = b.bit()?;
    if frame_only == 0 {
        b.skip(1)?; // mb_adaptive_frame_field_flag
    }
    b.skip(1)?; // direct_8x8_inference_flag
    let width = width_mbs.checked_mul(16)?;
    let height = (2 - frame_only)
        .checked_mul(height_units)?
        .checked_mul(16)?;
    if b.bit()? == 0 {
        return Some((width, height));
    }
    let (unit_x, unit_y) = match chroma {
        0 | 3 => (1, 2 - frame_only),
        2 => (2, 2 - frame_only),
        _ => (2, 2 * (2 - frame_only)),
    };
    let (left, right) = (b.ue()?, b.ue()?);
    let (top, bottom) = (b.ue()?, b.ue()?);
    Some((
        width.checked_sub(left.checked_add(right)?.checked_mul(unit_x)?)?,
        height.checked_sub(top.checked_add(bottom)?.checked_mul(unit_y)?)?,
    ))
}

/// A scaling list is variable length, so it has to be read to be skipped: an
/// entry of zero ends the deltas.
fn skip_scaling_list(b: &mut Bits, entries: u32) -> Option<()> {
    let mut last = 8i32;
    let mut next = 8i32;
    for _ in 0..entries {
        if next != 0 {
            next = (last + b.se()? + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// The first NAL unit of an Annex-B stream whose header byte is wanted.
fn find_nal(stream: &[u8], wanted: impl Fn(u8) -> bool) -> Option<&[u8]> {
    let mut at = 0;
    loop {
        let start = start_code(stream, at)? + 3;
        let end = start_code(stream, start).map_or(stream.len(), |next| {
            // A four-byte start code lends its leading zero to this NAL.
            if next > start && stream[next - 1] == 0 {
                next - 1
            } else {
                next
            }
        });
        let nal = stream.get(start..end)?;
        if nal.first().copied().is_some_and(&wanted) {
            return Some(nal);
        }
        at = end.max(start);
    }
}

fn start_code(stream: &[u8], from: usize) -> Option<usize> {
    stream
        .get(from..)?
        .windows(3)
        .position(|w| w == [0, 0, 1])
        .map(|at| at + from)
}

/// Drop the emulation prevention bytes, so the payload reads as the RBSP the
/// syntax is defined over.
fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u8;
    for &byte in nal {
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// A big-endian bit reader over an RBSP. Every read is fallible, so a truncated
/// parameter set reports no size rather than a wrong one.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.at / 8)?;
        let shift = 7 - self.at % 8;
        self.at += 1;
        Some(u32::from(byte >> shift) & 1)
    }

    /// At most 32 bits; a longer read is a bug in the caller, not bad input.
    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    fn skip(&mut self, count: u32) -> Option<()> {
        self.at = self.at.checked_add(count as usize)?;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// Unsigned Exp-Golomb. The prefix is capped at 31 zeros, which is already
    /// far past any legal value and keeps the shift below in range.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        ((1u32 << zeros) - 1).checked_add(self.bits(zeros)?)
    }

    /// Signed Exp-Golomb: the codes alternate positive and negative.
    fn se(&mut self) -> Option<i32> {
        let code = i64::from(self.ue()?);
        let magnitude = (code + 1) / 2;
        i32::try_from(if code % 2 == 0 { -magnitude } else { magnitude }).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parameter sets captured from the robot, with the size `ffprobe` reports
    /// for the same stream.
    #[test]
    fn captured_parameter_sets() {
        let cases = [
            (
                0x50u8,
                "42010101600000030000030000030000030096a003c08010e58dae49326b96700800001f480003aa7040",
                (1920, 1080),
            ),
            (
                0x50,
                "42010101600000030000030000030000030096a006a201e1636b924c9ae59c02000007d20000ea9c10",
                (848, 480),
            ),
            (0x4e, "6764001facd20350f68400000fa40003aa7010", (848, 480)),
        ];
        for (codec, sps, expected) in cases {
            let mut stream = vec![0, 0, 0, 1];
            stream.extend_from_slice(&hex::decode(sps).expect("hex"));
            assert_eq!(
                dimensions(codec, &stream),
                Some(expected),
                "codec {codec:#x}"
            );
        }
    }

    #[test]
    fn the_parameter_set_is_found_among_other_nal_units() {
        let vps = [0, 0, 0, 1, 0x40, 0x01, 0x0c];
        let sps = hex::decode(
            "42010101600000030000030000030000030096a006a201e1636b924c9ae59c02000007d20000ea9c10",
        )
        .expect("hex");
        let mut stream = vps.to_vec();
        stream.extend_from_slice(&[0, 0, 1]);
        stream.extend_from_slice(&sps);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xaf]);
        assert_eq!(dimensions(0x50, &stream), Some((848, 480)));
    }

    #[test]
    fn nothing_is_claimed_without_a_parameter_set() {
        let delta = [0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x09];
        assert_eq!(dimensions(0x50, &delta), None);
        assert_eq!(dimensions(0x4e, &delta), None);
        // The audio codec ids are not video, and G.711 carries no parameters.
        assert_eq!(dimensions(0x8a, &delta), None);
        assert_eq!(dimensions(0x50, &[]), None);
        // A parameter set cut short must not report half a size.
        let truncated = [0, 0, 0, 1, 0x42, 0x01, 0x01];
        assert_eq!(dimensions(0x50, &truncated), None);
    }

    #[test]
    fn emulation_prevention_bytes_are_dropped() {
        assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3, 2]), [0, 0, 1, 0, 0, 2]);
        // Only a 00 00 03 run is an escape; 00 03 and 03 alone are data.
        assert_eq!(rbsp(&[0, 3, 0, 3, 3]), [0, 3, 0, 3, 3]);
        // The counter restarts after an escape, so 00 00 03 03 keeps the second.
        assert_eq!(rbsp(&[0, 0, 3, 3]), [0, 0, 3]);
    }

    #[test]
    fn exp_golomb_codes() {
        // 1 | 010 | 011 | 00100 -> 0, 1, 2, 3
        let mut b = Bits::new(&[0b1010_0110, 0b0100_0000]);
        assert_eq!(b.ue(), Some(0));
        assert_eq!(b.ue(), Some(1));
        assert_eq!(b.ue(), Some(2));
        assert_eq!(b.ue(), Some(3));
        assert_eq!(b.ue(), None, "a truncated code is not a value");

        let mut b = Bits::new(&[0b1010_0110, 0b0100_0000]);
        assert_eq!(b.se(), Some(0));
        assert_eq!(b.se(), Some(1));
        assert_eq!(b.se(), Some(-1));
        assert_eq!(b.se(), Some(2));
    }
}
