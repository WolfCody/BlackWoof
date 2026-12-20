//! Local state: last playback and explicit user preferences. Atomic writes (temp, fsync,
//! rename). No history, library cache, statistics, or network access.

use std::fs::{self, File};
use std::io::{Read, Write};
use crate::audio_engine::SoundMode;
use crate::equalizer::{EqSettings, BANDS, MIN_GAIN_DB, MAX_GAIN_DB};
use crate::playlist::Repeat;
use std::path::Path;

const FILE_NAME: &str = "last_playback.txt";
const TMP_NAME: &str = "last_playback.tmp";
const MAGIC: &str = "BLACKWOOF1";
const LAST_MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Last {
    pub uri: String,
    pub position_ms: u64,
    /// Kept only so the restored track can be shown without querying anything at start.
    pub title: String,
    pub artist: String,
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

pub fn save(dir: &Path, last: &Last) -> std::io::Result<()> {
    let text = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        MAGIC,
        one_line(&last.uri),
        last.position_ms,
        one_line(&last.title),
        one_line(&last.artist)
    );
    let tmp = dir.join(TMP_NAME);
    let mut file = File::create(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, dir.join(FILE_NAME))
}

/// Forget a permanently deleted track, including an interrupted atomic write.
pub fn clear_last(dir: &Path) -> std::io::Result<()> {
    for name in [TMP_NAME, FILE_NAME] {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => {},
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn load(dir: &Path) -> Option<Last> {
    let mut text = String::new();
    File::open(dir.join(FILE_NAME)).ok()?.take(LAST_MAX_BYTES + 1)
        .read_to_string(&mut text).ok()?;
    if text.len() as u64 > LAST_MAX_BYTES { return None; }
    let mut lines = text.lines();
    if lines.next()? != MAGIC {
        return None;
    }
    let uri = lines.next()?.to_string();
    let position_ms = lines.next()?.trim().parse().ok()?;
    let title = lines.next()?.to_string();
    let artist = lines.next().unwrap_or("").to_string();
    if uri.is_empty() {
        return None;
    }
    Some(Last { uri, position_ms, title, artist })
}

// Fixed-length versioned preferences, independent of the previous last-playback format.
// 4 magic bytes + 6 one-byte fields + 10 signed gain bytes = 20 bytes.
const SETTINGS: &str = "settings.cfg";
const SETTINGS_TMP: &str = "settings.cfg.tmp";
const SETTINGS_LEN: usize = 10 + BANDS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub english: bool,
    pub red: bool,
    pub mode: SoundMode,
    pub shuffle: bool,
    pub repeat: Repeat,
    pub eq: EqSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self { english: false, red: false, mode: SoundMode::Gaming,
            shuffle: false, repeat: Repeat::Off, eq: EqSettings::FLAT }
    }
}

impl Settings {
    fn encode(self) -> [u8; SETTINGS_LEN] {
        let mut bytes = [0; SETTINGS_LEN];
        bytes[..4].copy_from_slice(b"BWS1");
        bytes[4] = u8::from(self.english);
        bytes[5] = u8::from(self.red);
        bytes[6] = if self.mode == SoundMode::Professional { 1 } else { 0 };
        bytes[7] = u8::from(self.shuffle);
        bytes[8] = match self.repeat { Repeat::Off => 0, Repeat::All => 1, Repeat::One => 2 };
        bytes[9] = u8::from(self.eq.enabled);
        for (out, gain) in bytes[10..].iter_mut().zip(self.eq.gains) { *out = gain as u8; }
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != SETTINGS_LEN || &bytes[..4] != b"BWS1" { return None; }
        if [4, 5, 6, 7, 9].iter().any(|&i| bytes[i] > 1) || bytes[8] > 2 { return None; }
        let mut gains = [0; BANDS];
        for (gain, &byte) in gains.iter_mut().zip(&bytes[10..]) {
            let value = byte as i8;
            if !(MIN_GAIN_DB..=MAX_GAIN_DB).contains(&value) { return None; }
            *gain = value;
        }
        Some(Self {
            english: bytes[4] == 1, red: bytes[5] == 1,
            mode: if bytes[6] == 1 { SoundMode::Professional } else { SoundMode::Gaming },
            shuffle: bytes[7] == 1,
            repeat: match bytes[8] { 1 => Repeat::All, 2 => Repeat::One, _ => Repeat::Off },
            eq: EqSettings { enabled: bytes[9] == 1, gains },
        })
    }
}

pub fn load_settings(dir: &Path) -> Option<Settings> {
    // Bounded read, even if the file is damaged or unexpectedly large.
    let mut bytes = Vec::with_capacity(SETTINGS_LEN + 1);
    File::open(dir.join(SETTINGS)).ok()?.take((SETTINGS_LEN + 1) as u64)
        .read_to_end(&mut bytes).ok()?;
    Settings::decode(&bytes)
}

pub fn save_settings(dir: &Path, settings: Settings) -> std::io::Result<()> {
    let tmp = dir.join(SETTINGS_TMP);
    let mut file = File::create(&tmp)?;
    file.write_all(&settings.encode())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, dir.join(SETTINGS))?;
    // Persist the rename as well. The file itself is already complete.
    File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_roundtrip_and_reject_invalid_data() {
        let s = Settings { english: true, red: true, mode: SoundMode::Professional,
            shuffle: true, repeat: Repeat::One,
            eq: EqSettings { enabled: true, gains: [-12, -5, 0, 1, 2, 3, 4, 5, 6, 12] } };
        let mut bytes = s.encode();
        assert_eq!(bytes.len(), 20);
        assert_eq!(Settings::decode(&bytes), Some(s));
        assert_eq!(Settings::decode(&bytes[..19]), None);
        bytes[10] = 127;
        assert_eq!(Settings::decode(&bytes), None);
        bytes = s.encode();
        bytes[8] = 3;
        assert_eq!(Settings::decode(&bytes), None);
        bytes = s.encode();
        bytes[0] = b'X';
        assert_eq!(Settings::decode(&bytes), None);
    }

    #[test]
    fn every_named_preset_roundtrips_without_changing_settings_format() {
        use crate::equalizer::EqPreset;
        for preset in EqPreset::ALL {
            let settings = Settings { eq: EqSettings { enabled: preset.enabled(), gains: preset.gains() }, ..Settings::default() };
            let bytes = settings.encode();
            assert_eq!(bytes.len(), 20);
            let restored = Settings::decode(&bytes).unwrap();
            assert_eq!(restored, settings);
            assert_eq!(EqPreset::from_settings(restored.eq), Some(preset));
        }
    }

    #[test]
    fn last_playback_round_trip_replaces_previous_and_rejects_bad_data() {
        let dir = std::env::temp_dir().join(format!("bw-storage-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }
        let _cleanup = Cleanup(dir.clone());
        let mut last = Last {
            uri: "content://media/external/audio/media/12".into(),
            position_ms: 42_000, title: "Трек".into(), artist: "Wolf".into(),
        };
        save(&dir, &last).unwrap();
        assert_eq!(load(&dir), Some(last.clone()));
        last.position_ms = 90_000;
        save(&dir, &last).unwrap();
        assert_eq!(load(&dir), Some(last));
        assert!(!dir.join(TMP_NAME).exists());
        fs::write(dir.join(FILE_NAME), "BLACKWOOF1\nuri\ninvalid\n").unwrap();
        assert_eq!(load(&dir), None);
        fs::write(dir.join(FILE_NAME), format!("BLACKWOOF1\nuri\n0\n{}\nartist\n", "x".repeat(LAST_MAX_BYTES as usize))).unwrap();
        assert_eq!(load(&dir), None);
    }
}
