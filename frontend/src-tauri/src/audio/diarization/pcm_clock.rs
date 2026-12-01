use std::{fs::File, io::{self, Read, Seek, SeekFrom}, path::Path};

pub(super) fn verified_batch_pcm_wave(path: &Path) -> bool {
    matches!(File::open(path).and_then(|mut file| {
        let len = file.metadata()?.len();
        verify(&mut file, len)
    }), Ok(true))
}

// A plain PCM WAVE has no edit list, priming, or alternate sample timeline:
// sample zero is the first frame of its sole data chunk for both decoders.
// Reject everything we do not recognize, and never read the audio payload.
fn verify(file: &mut (impl Read + Seek), len: u64) -> io::Result<bool> {
    let mut header = [0; 12];
    file.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" || u32_at(&header, 4) as u64 + 8 != len {
        return Ok(false);
    }

    let mut next = 12;
    let mut frame_bytes = 0;
    let mut has_data = false;
    for _ in 0..64 {
        if next == len {
            return Ok(has_data);
        }
        file.seek(SeekFrom::Start(next))?;
        let mut chunk = [0; 8];
        file.read_exact(&mut chunk)?;
        let size = u32_at(&chunk, 4);
        next += 8 + u64::from(size) + u64::from(size % 2);
        if next > len { return Ok(false); }
        match &chunk[..4] {
            b"fmt " if frame_bytes == 0 && size == 16 => {
                let mut fmt = [0; 16];
                file.read_exact(&mut fmt)?;
                let channels = u16_at(&fmt, 2);
                let rate = u32_at(&fmt, 4);
                if u16_at(&fmt, 0) != 1 || u16_at(&fmt, 14) != 16
                    || !(1..=2).contains(&channels) || rate != super::super::decoder::BATCH_SAMPLE_RATE {
                    return Ok(false);
                }
                frame_bytes = u32::from(channels) * 2;
                if u32::from(u16_at(&fmt, 12)) != frame_bytes || u32_at(&fmt, 8) != rate * frame_bytes {
                    return Ok(false);
                }
            }
            b"data" if !has_data && frame_bytes != 0 && size > 0 && size % frame_bytes == 0 => {
                has_data = true;
            }
            b"LIST" if size >= 4 => {
                let mut kind = [0; 4];
                file.read_exact(&mut kind)?;
                if &kind != b"INFO" { return Ok(false); }
            }
            b"JUNK" | b"PAD " => {}
            _ => return Ok(false),
        }
    }
    Ok(false)
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
