#![cfg_attr(not(test), allow(dead_code))]

use crate::h264_sps::{BitReader, rbsp_from_ebsp, read_ue};

pub const VPS: u8 = 32;
pub const SPS: u8 = 33;
pub const PPS: u8 = 34;

const NAL_HEADER_BYTES: usize = 2;
const PROFILE_TIER_LEVEL_BYTES: usize = 12;
const NAL_LENGTH_SIZE_MINUS_ONE: u8 = 3;

pub fn nal_type(unit: &[u8]) -> Option<u8> {
    match unit {
        [first, second, ..] if first & 0x80 == 0 && second & 0x07 != 0 => Some((first >> 1) & 0x3f),
        _ => None,
    }
}

pub fn is_picture(unit_type: u8) -> bool {
    unit_type < 32
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpsSummary {
    profile_tier_level: [u8; PROFILE_TIER_LEVEL_BYTES],
    temporal_layers: u8,
    temporal_id_nested: bool,
    chroma_format_idc: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
}

fn parse_sps(sps: &[u8]) -> Result<SpsSummary, String> {
    let rbsp = rbsp_from_ebsp(&sps[NAL_HEADER_BYTES..]);
    if rbsp.len() < 1 + PROFILE_TIER_LEVEL_BYTES {
        return Err("H.265 SPS is too short for its profile_tier_level".to_owned());
    }
    let max_sub_layers_minus1 = (rbsp[0] >> 1) & 0x07;
    if max_sub_layers_minus1 > 6 {
        return Err("H.265 SPS declares more than seven temporal sub-layers".to_owned());
    }
    let mut profile_tier_level = [0; PROFILE_TIER_LEVEL_BYTES];
    profile_tier_level.copy_from_slice(&rbsp[1..=PROFILE_TIER_LEVEL_BYTES]);

    let mut reader = BitReader::new(&rbsp[1 + PROFILE_TIER_LEVEL_BYTES..]);
    let mut sub_layers = Vec::with_capacity(usize::from(max_sub_layers_minus1));
    for _ in 0..max_sub_layers_minus1 {
        sub_layers.push((reader.read_bit()?, reader.read_bit()?));
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            reader.read_bits(2)?;
        }
    }
    for (profile_present, level_present) in sub_layers {
        if profile_present {
            for _ in 0..11 {
                reader.read_bits(8)?;
            }
        }
        if level_present {
            reader.read_bits(8)?;
        }
    }
    read_ue(&mut reader)?;
    let chroma_format_idc = read_ue(&mut reader)?;
    if chroma_format_idc > 3 {
        return Err("H.265 SPS chroma_format_idc is out of range".to_owned());
    }
    if chroma_format_idc == 3 {
        reader.read_bit()?;
    }
    read_ue(&mut reader)?;
    read_ue(&mut reader)?;
    if reader.read_bit()? {
        for _ in 0..4 {
            read_ue(&mut reader)?;
        }
    }
    let bit_depth_luma_minus8 = read_ue(&mut reader)?;
    let bit_depth_chroma_minus8 = read_ue(&mut reader)?;
    if bit_depth_luma_minus8 > 7 || bit_depth_chroma_minus8 > 7 {
        return Err("H.265 SPS bit depth is out of range".to_owned());
    }
    Ok(SpsSummary {
        profile_tier_level,
        temporal_layers: max_sub_layers_minus1 + 1,
        temporal_id_nested: rbsp[0] & 0x01 != 0,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma_minus8: bit_depth_luma_minus8 as u8,
        bit_depth_chroma_minus8: bit_depth_chroma_minus8 as u8,
    })
}

pub fn hvcc_record(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, String> {
    for (unit, expected) in [(vps, VPS), (sps, SPS), (pps, PPS)] {
        if unit.len() <= NAL_HEADER_BYTES || nal_type(unit) != Some(expected) {
            return Err("H.265 VPS/SPS/PPS parameter sets are malformed".to_owned());
        }
    }
    let summary = parse_sps(sps)?;
    let mut record = Vec::with_capacity(23 + 3 * 5 + vps.len() + sps.len() + pps.len());
    record.push(1);
    record.extend_from_slice(&summary.profile_tier_level);
    record.extend_from_slice(&[0xf0, 0x00, 0xfc]);
    record.push(0xfc | summary.chroma_format_idc);
    record.push(0xf8 | summary.bit_depth_luma_minus8);
    record.push(0xf8 | summary.bit_depth_chroma_minus8);
    record.extend_from_slice(&[0x00, 0x00]);
    record.push(
        (summary.temporal_layers << 3)
            | (u8::from(summary.temporal_id_nested) << 2)
            | NAL_LENGTH_SIZE_MINUS_ONE,
    );
    record.push(3);
    for (unit_type, unit) in [(VPS, vps), (SPS, sps), (PPS, pps)] {
        let length = u16::try_from(unit.len())
            .map_err(|_| "H.265 parameter set exceeds the hvcC 16-bit bound".to_owned())?;
        record.push(0x80 | unit_type);
        record.extend_from_slice(&1_u16.to_be_bytes());
        record.extend_from_slice(&length.to_be_bytes());
        record.extend_from_slice(unit);
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).expect("hex"))
            .collect()
    }

    const VIDEOTOOLBOX_VPS: &str = "40010c01ffff016000000300b0000003000003005a170240";
    const VIDEOTOOLBOX_SPS: &str =
        "420101016000000300b0000003000003005aa0064201e16205ee45914bff2e7f13fac05a8101010040";
    const VIDEOTOOLBOX_PPS: &str = "4401c072f45364";
    const VIDEOTOOLBOX_HVCC: &str = "010160000000b000000000005af000fcfdf8f800000f03a00001001840010c01ffff016000000300b0000003000003005a170240a100010029420101016000000300b0000003000003005aa0064201e16205ee45914bff2e7f13fac05a8101010040a2000100074401c072f45364";

    #[test]
    fn hvcc_matches_the_record_ffmpeg_muxes_for_a_hardware_encoder() {
        let record = hvcc_record(
            &hex(VIDEOTOOLBOX_VPS),
            &hex(VIDEOTOOLBOX_SPS),
            &hex(VIDEOTOOLBOX_PPS),
        )
        .expect("hvcC");
        assert_eq!(record, hex(VIDEOTOOLBOX_HVCC));
        assert_eq!(record[21] & 0x03, 3);
    }

    #[test]
    fn hvcc_header_matches_ffmpeg_for_x265_parameter_sets() {
        let record = hvcc_record(
            &hex("40010c01ffff01600000030090000003000003005a959809"),
            &hex("42010101600000030090000003000003005aa0064201e165959a4932bc05a020000003002000000303c1"),
            &hex("4401c172b46240"),
        )
        .expect("hvcC");
        let ffmpeg = hex("0101600000009000000000005af000fcfdf8f800000f04");
        assert_eq!(record[..22], ffmpeg[..22]);
        assert_eq!(record[22], 3);
    }

    #[test]
    fn sps_profile_tier_level_survives_emulation_prevention_and_sub_layers() {
        let summary = parse_sps(&hex(VIDEOTOOLBOX_SPS)).expect("SPS");
        assert_eq!(summary.profile_tier_level[0], 0x01);
        assert_eq!(summary.profile_tier_level[1..5], [0x60, 0, 0, 0]);
        assert_eq!(summary.profile_tier_level[5..11], [0xb0, 0, 0, 0, 0, 0]);
        assert_eq!(summary.profile_tier_level[11], 0x5a);
        assert_eq!(summary.temporal_layers, 1);
        assert!(summary.temporal_id_nested);
        assert_eq!(summary.chroma_format_idc, 1);
        assert_eq!(summary.bit_depth_luma_minus8, 0);

        let mut layered = hex(VIDEOTOOLBOX_SPS);
        layered[2] = 0x03;
        let mut rbsp = rbsp_from_ebsp(&layered[2..]);
        let tail = rbsp.split_off(13);
        rbsp.extend_from_slice(&[0b0000_0000, 0b0000_0000]);
        rbsp.extend_from_slice(&tail);
        layered.truncate(2);
        layered.extend_from_slice(&rbsp);
        let summary = parse_sps(&layered).expect("two-layer SPS");
        assert_eq!(summary.temporal_layers, 2);
        assert_eq!(summary.chroma_format_idc, 1);
    }

    #[test]
    fn malformed_parameter_sets_are_rejected() {
        let vps = hex(VIDEOTOOLBOX_VPS);
        let sps = hex(VIDEOTOOLBOX_SPS);
        let pps = hex(VIDEOTOOLBOX_PPS);
        assert!(hvcc_record(&sps, &vps, &pps).is_err());
        assert!(hvcc_record(&vps, &sps[..8], &pps).is_err());
        assert!(hvcc_record(&vps, &sps, &[0x44]).is_err());
        assert!(hvcc_record(&vps, &[0x42, 0x01], &pps).is_err());
    }

    #[test]
    fn nal_headers_decode_the_six_bit_type() {
        assert_eq!(nal_type(&[0x40, 0x01]), Some(VPS));
        assert_eq!(nal_type(&[0x26, 0x01]), Some(19));
        assert_eq!(nal_type(&[0x02, 0x01]), Some(1));
        assert_eq!(nal_type(&[0x40, 0x00]), None);
        assert_eq!(nal_type(&[0xc0, 0x01]), None);
        assert_eq!(nal_type(&[0x40]), None);
        assert!(is_picture(19) && is_picture(1) && !is_picture(SPS));
    }
}
