//! Test helpers (compiled for tests only).

use std::fs::File;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Tests that open or inspect file descriptors hold this lock for their whole duration,
/// so a descriptor number cannot be recycled by a test running concurrently.
static FD_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_fd() -> MutexGuard<'static, ()> {
    FD_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Deterministic test signal: a ramp, slightly different on every channel.
pub fn wav_sample(frame: u32, channel: u16) -> i16 {
    let ramp = (frame % 200) as i32 - 100;
    (ramp * 100 + (channel as i32) * 7) as i16
}

/// A 16-bit PCM WAV file held in memory.
pub fn wav_bytes(rate: u32, channels: u16, frames: u32) -> Vec<u8> {
    let data_len = frames * (channels as u32) * 2;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVE");
    v.extend_from_slice(b"fmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes()); // PCM
    v.extend_from_slice(&channels.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * (channels as u32) * 2).to_le_bytes()); // byte rate
    v.extend_from_slice(&(channels * 2).to_le_bytes()); // block align
    v.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..frames {
        for channel in 0..channels {
            v.extend_from_slice(&wav_sample(frame, channel).to_le_bytes());
        }
    }
    v
}

/// Writes `bytes` to a temp file, opens it for reading and unlinks it: the returned
/// `File` is the only thing keeping the data alive.
pub fn open_temp(bytes: &[u8]) -> File {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let mut path = std::env::temp_dir();
    path.push(format!(
        "blackwoof-test-{}-{}.bin",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::write(&path, bytes).expect("write temp file");
    let file = File::open(&path).expect("open temp file");
    let _ = std::fs::remove_file(&path);
    file
}

/// Deterministic full-range test value for 16-, 24- or 32-bit PCM: extremes first, then
/// pseudo-random values that make every source bit toggle.
pub fn pcm_value(bits: u32, frame: u32, channel: u16) -> i32 {
    assert!(matches!(bits, 16 | 24 | 32));
    let max = ((1i64 << (bits - 1)) - 1) as i32;
    let min = (-(1i64 << (bits - 1))) as i32;
    match frame {
        0 => 0,
        1 => max,
        2 => min,
        3 => 1,
        4 => -1,
        _ => {
            let mut x = frame.wrapping_mul(0x9E37_79B1)
                ^ (u32::from(channel) + 1).wrapping_mul(0x85EB_CA6B);
            x ^= x >> 15;
            x = x.wrapping_mul(0x2C1B_3C6D);
            x ^= x >> 12;
            x = x.wrapping_mul(0x297A_2D39);
            x ^= x >> 15;
            // The low `bits` bits, sign-extended.
            if bits == 32 { x as i32 } else { ((x << (32 - bits)) as i32) >> (32 - bits) }
        }
    }
}

/// A 24-bit PCM WAV file held in memory (samples from `pcm_value(24, ..)`).
pub fn wav24_bytes(rate: u32, channels: u16, frames: u32) -> Vec<u8> {
    let data_len = frames * u32::from(channels) * 3;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes()); // PCM
    v.extend_from_slice(&channels.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * u32::from(channels) * 3).to_le_bytes());
    v.extend_from_slice(&(channels * 3).to_le_bytes());
    v.extend_from_slice(&24u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..frames {
        for channel in 0..channels {
            v.extend_from_slice(&pcm_value(24, frame, channel).to_le_bytes()[..3]);
        }
    }
    v
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x07 } else { crc << 1 };
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8005 } else { crc << 1 };
        }
    }
    crc
}

/// A FLAC file in memory with "verbatim" subframes (the samples stored as they are; no
/// prediction). Supports 16, 24 and 32 bits, independent channels, fixed 4096-frame blocks. The point
/// is not compression but a file whose exact content is known, with correct CRCs, so that a
/// test can tell whether the decoder returns every bit.
pub fn flac_verbatim_bytes(rate: u32, channels: u16, bits: u32, frames: u32) -> Vec<u8> {
    flac_verbatim_with_md5(rate, channels, bits, frames, [0; 16])
}

/// The MD5 a FLAC encoder stores for this audio: over the interleaved samples, little-endian,
/// each rounded up to whole bytes (`flac_verbatim_bytes` content).
pub fn flac_md5(channels: u16, bits: u32, frames: u32) -> [u8; 16] {
    use symphonia::core::io::Monitor;
    let mut md5 = symphonia::core::checksum::Md5::default();
    let bytes = (bits / 8) as usize;
    for frame in 0..frames {
        for channel in 0..channels {
            md5.process_buf_bytes(&pcm_value(bits, frame, channel).to_le_bytes()[..bytes]);
        }
    }
    md5.md5()
}

/// Same file as `flac_verbatim_bytes` with `md5` stored in STREAMINFO (all zeros = "none").
pub fn flac_verbatim_with_md5(
    rate: u32,
    channels: u16,
    bits: u32,
    frames: u32,
    md5: [u8; 16],
) -> Vec<u8> {
    assert!(bits == 16 || bits == 24 || bits == 32);
    const BLOCK: u32 = 4096;
    let mut out = b"fLaC".to_vec();
    // STREAMINFO: the last (only) metadata block.
    out.extend_from_slice(&[0x80, 0, 0, 34]);
    out.extend_from_slice(&(BLOCK as u16).to_be_bytes()); // min block size
    out.extend_from_slice(&(BLOCK as u16).to_be_bytes()); // max block size
    out.extend_from_slice(&[0; 6]); // min/max frame size: unknown
    let packed: u64 = (u64::from(rate) << 44)
        | (u64::from(channels - 1) << 41)
        | (u64::from(bits - 1) << 36)
        | u64::from(frames);
    out.extend_from_slice(&packed.to_be_bytes());
    out.extend_from_slice(&md5);

    let bytes_per_sample = (bits / 8) as usize;
    let size_code: u8 = match bits {
        16 => 4,
        24 => 6,
        32 => 7,
        _ => unreachable!("validated above"),
    };
    let mut start = 0u32;
    let mut index = 0u8;
    while start < frames {
        let n = BLOCK.min(frames - start);
        let mut frame = vec![0xFF, 0xF8, 0x70];
        frame.push(((channels - 1) as u8) << 4 | size_code << 1);
        frame.push(index); // frame number, UTF-8 coded (small numbers are one byte)
        frame.extend_from_slice(&((n - 1) as u16).to_be_bytes());
        frame.push(crc8(&frame));
        for channel in 0..channels {
            frame.push(0x02); // subframe header: VERBATIM, no wasted bits
            for i in 0..n {
                let v = pcm_value(bits, start + i, channel);
                frame.extend_from_slice(&v.to_be_bytes()[4 - bytes_per_sample..]);
            }
        }
        let crc = crc16(&frame);
        frame.extend_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&frame);
        start += n;
        index += 1;
        assert!(index < 0x80, "too many blocks for the one-byte frame number");
    }
    out
}
