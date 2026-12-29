use super::readers::{bytes, little32};
use std::io::{self, Read, Seek, SeekFrom};

pub(super) fn valid_wav(reader: &mut (impl Read + Seek), length: u64) -> io::Result<bool> {
    let header = bytes::<12>(reader)?;
    let end = u64::from(little32(&header[4..8])) + 8;
    if end < 12 || end > length {
        return Ok(false);
    }
    let mut data_seen = false;
    let mut sample_alignment = None;
    while reader.stream_position()? < end {
        let chunk = bytes::<8>(reader)?;
        let size = u64::from(little32(&chunk[4..]));
        let start = reader.stream_position()?;
        let Some(next) = start
            .checked_add(size)
            .and_then(|value| value.checked_add(size % 2))
        else {
            return Ok(false);
        };
        if next > end {
            return Ok(false);
        }
        if &chunk[..4] == b"fmt " {
            if sample_alignment.is_some() || size < 16 {
                return Ok(false);
            }
            let format = bytes::<16>(reader)?;
            let mut kind = u16::from_le_bytes([format[0], format[1]]);
            let channels = u16::from_le_bytes([format[2], format[3]]);
            let rate = little32(&format[4..8]);
            let alignment = u16::from_le_bytes([format[12], format[13]]);
            let byte_rate = little32(&format[8..12]);
            let depth = u16::from_le_bytes([format[14], format[15]]);
            if channels == 0 || rate == 0 || alignment == 0 || byte_rate == 0 {
                return Ok(false);
            }
            let extensible = kind == 0xfffe;
            if extensible {
                // WAVE_FORMAT_EXTENSIBLE 必须包含完整扩展和可确认的采样子类型。
                if size < 40 {
                    return Ok(false);
                }
                let extra = bytes::<24>(reader)?;
                let cb_size = u16::from_le_bytes([extra[0], extra[1]]);
                let valid_bits = u16::from_le_bytes([extra[2], extra[3]]);
                let mask = little32(&extra[4..8]);
                let subformat = &extra[8..24];
                if cb_size < 22
                    || u64::from(cb_size) + 18 != size
                    || valid_bits == 0
                    || valid_bits > depth
                    || depth % 8 != 0
                    || mask & !0x3ffff != 0
                    || (mask != 0 && mask.count_ones() != u32::from(channels))
                    || subformat[1..]
                        != [
                            0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
                        ]
                    || !matches!(subformat[0], 1 | 3)
                    || (subformat[0] == 3 && valid_bits != depth)
                {
                    return Ok(false);
                }
                kind = u16::from(subformat[0]);
            }
            // 只有能核实采样帧或压缩块布局的编码才能授权改名。
            match kind {
                1 | 3 | 6 | 7 => {
                    if !extensible && size != 16 && (size != 18 || bytes::<2>(reader)? != [0, 0]) {
                        return Ok(false);
                    }
                    let frame = u32::from(channels) * u32::from(depth).div_ceil(8);
                    if depth == 0
                        || (kind == 3 && !matches!(depth, 32 | 64))
                        || (matches!(kind, 6 | 7) && depth != 8)
                        || frame != u32::from(alignment)
                        || rate.checked_mul(frame) != Some(byte_rate)
                    {
                        return Ok(false);
                    }
                }
                2 | 0x11 => {
                    if depth != 4 || !valid_adpcm(reader, size, kind, channels, alignment)? {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
            sample_alignment = Some(u64::from(alignment));
        } else if &chunk[..4] == b"data" {
            if !sample_alignment.is_some_and(|alignment| size % alignment == 0) {
                return Ok(false);
            }
            data_seen = true;
        }
        reader.seek(SeekFrom::Start(next))?;
    }
    Ok(data_seen)
}

fn valid_adpcm(
    reader: &mut impl Read,
    size: u64,
    kind: u16,
    channels: u16,
    alignment: u16,
) -> io::Result<bool> {
    if size < 20 || channels > 2 || alignment % channels != 0 {
        return Ok(false);
    }
    let extra = u16::from_le_bytes(bytes::<2>(reader)?);
    let samples = u32::from(u16::from_le_bytes(bytes::<2>(reader)?));
    let block = u32::from(alignment / channels);
    if size != 18 + u64::from(extra) {
        return Ok(false);
    }
    if kind == 0x11 {
        // IMA：每声道四字节块头含首个采样，之后每四字节编码八个采样。
        return Ok(extra == 2 && block % 4 == 0 && samples == 1 + (block - 4) * 2);
    }
    // Microsoft：每声道七字节块头含两个采样，扩展内还须有完整的预测系数表。
    if extra < 4 || block < 7 || samples != 2 + (block - 7) * 2 {
        return Ok(false);
    }
    let pairs = u16::from_le_bytes(bytes::<2>(reader)?);
    if !(7..=256).contains(&pairs) || extra != 4 + 4 * pairs {
        return Ok(false);
    }
    // 前七组系数由格式规定，后续可追加自定义预测器。
    let table = bytes::<28>(reader)?;
    let standard = [
        256i16, 0, 512, -256, 0, 0, 192, 64, 240, 0, 460, -208, 392, -232,
    ];
    Ok(table
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(i16::from_le_bytes)
        .eq(standard))
}
