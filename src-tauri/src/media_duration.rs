//! Read container duration without creating a decoder or reading the media payload.
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const ASF_HEADER: [u8; 16] = [
    0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62, 0xce, 0x6c,
];
const ASF_FILE_PROPERTIES: [u8; 16] = [
    0xa1, 0xdc, 0xab, 0x8c, 0x47, 0xa9, 0xcf, 0x11, 0x8e, 0xe4, 0x00, 0xc0, 0x0c, 0x20, 0x53, 0x65,
];

fn bytes<const N: usize>(reader: &mut (impl Read + Seek), offset: u64) -> Option<[u8; N]> {
    let mut result = [0; N];
    reader.seek(SeekFrom::Start(offset)).ok()?;
    reader.read_exact(&mut result).ok()?;
    Some(result)
}
fn positive(seconds: f64) -> Option<f64> {
    (seconds.is_finite() && seconds > 0.0).then_some(seconds)
}

fn mp4(reader: &mut (impl Read + Seek), start: u64, end: u64, inside_moov: bool) -> Option<f64> {
    let mut position = start;
    for _ in 0..4096 {
        if position.checked_add(8)? > end {
            return None;
        }
        let header = bytes::<8>(reader, position)?;
        let short_size = u32::from_be_bytes(header[..4].try_into().ok()?);
        let (size, header_size) = match short_size {
            0 => (end - position, 8),
            1 => (u64::from_be_bytes(bytes::<8>(reader, position + 8)?), 16),
            n => (u64::from(n), 8),
        };
        let next = position.checked_add(size)?;
        if size < header_size || next > end {
            return None;
        }
        let payload = position + header_size;
        match &header[4..8] {
            b"moov" if !inside_moov => {
                if let Some(duration) = mp4(reader, payload, next, true) {
                    return Some(duration);
                }
            }
            b"mvhd" if inside_moov => {
                if payload.checked_add(4)? > next {
                    return None;
                }
                let version = bytes::<4>(reader, payload)?[0];
                let (scale, duration) = match version {
                    0 if payload.checked_add(20)? <= next => {
                        let value = bytes::<8>(reader, payload + 12)?;
                        let duration = u32::from_be_bytes(value[4..].try_into().ok()?);
                        if duration == u32::MAX {
                            return None;
                        }
                        (
                            u32::from_be_bytes(value[..4].try_into().ok()?),
                            u64::from(duration),
                        )
                    }
                    1 if payload.checked_add(32)? <= next => {
                        let value = bytes::<12>(reader, payload + 20)?;
                        let duration = u64::from_be_bytes(value[4..].try_into().ok()?);
                        if duration == u64::MAX {
                            return None;
                        }
                        (u32::from_be_bytes(value[..4].try_into().ok()?), duration)
                    }
                    _ => return None,
                };
                if scale == 0 {
                    return None;
                }
                return positive(duration as f64 / f64::from(scale));
            }
            _ => {}
        }
        position = next;
    }
    None
}

fn asf(reader: &mut (impl Read + Seek), length: u64) -> Option<f64> {
    let header = bytes::<30>(reader, 0)?;
    let end = u64::from_le_bytes(header[16..24].try_into().ok()?);
    let count = u32::from_le_bytes(header[24..28].try_into().ok()?);
    if end < 30 || end > length || count > 4096 {
        return None;
    }
    let mut position = 30u64;
    for _ in 0..count {
        if position.checked_add(24)? > end {
            return None;
        }
        let object = bytes::<24>(reader, position)?;
        let size = u64::from_le_bytes(object[16..].try_into().ok()?);
        let next = position.checked_add(size)?;
        if size < 24 || next > end {
            return None;
        }
        if object[..16] == ASF_FILE_PROPERTIES {
            if size < 104 {
                return None;
            }
            let properties = bytes::<80>(reader, position + 24)?;
            let play = u64::from_le_bytes(properties[40..48].try_into().ok()?);
            let preroll = u64::from_le_bytes(properties[56..64].try_into().ok()?);
            let flags = u32::from_le_bytes(properties[64..68].try_into().ok()?);
            if flags & 1 != 0 {
                return None;
            } // Broadcast streams have no fixed duration.
            return positive(play as f64 / 10_000_000.0 - preroll as f64 / 1000.0);
        }
        position = next;
    }
    None
}

fn duration(reader: &mut (impl Read + Seek), length: u64) -> Option<f64> {
    let header = bytes::<16>(reader, 0)?;
    if header == ASF_HEADER {
        return asf(reader, length);
    }
    match &header[4..8] {
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip" => mp4(reader, 0, length, false),
        _ => None,
    }
}

pub fn read_duration(path: &Path) -> Option<f64> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    duration(&mut file, length)
}
