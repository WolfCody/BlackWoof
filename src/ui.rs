//! The text interface, composed in Rust. Java is a thin renderer: it draws the lines below
//! and reports which button id was pressed. Language and text color are local preferences.
//!
//! Screen format, one line per row, fields separated by `|`:
//!   `S|gray` or `S|red`        text color for the whole screen
//!   `K|player` or `K|library`  which screen this is (for the Back key); `library` stands for
//!                              every screen except the player (Sound, Equalizer, Music)
//!   `V|screen`                 exact Rust screen identity (scroll restoration)
//!   `T|text`                   plain text
//!   `B|id|text`                one pressable text
//!   `H|id|text|id|text|...`    pressable texts side by side
//!   `X|lang|title|uri`              track actions, bound to the exact displayed content URI
//!   `LIST|n`                   a list of n rows; row i is asked with the item call

use crate::audio_engine::SoundMode;
use crate::equalizer::{EqPreset, EqSettings, BANDS, FREQS_HZ};
use crate::error::ErrorKind;
use crate::playlist::{Repeat, Track};

pub const ID_PREV: i32 = 1;
pub const ID_PLAY_PAUSE: i32 = 2;
pub const ID_NEXT: i32 = 3;
pub const ID_SHUFFLE: i32 = 4;
pub const ID_REPEAT: i32 = 5;
pub const ID_MUSIC: i32 = 6;
pub const ID_LANG: i32 = 7;
pub const ID_RED: i32 = 8;
pub const ID_REFRESH: i32 = 9;
pub const ID_BACK: i32 = 10;
pub const ID_SOUND: i32 = 11;
pub const ID_EQ: i32 = 12;
pub const ID_EQ_TOGGLE: i32 = 13;
pub const ID_EQ_DOWN3: i32 = 14;
pub const ID_EQ_DOWN1: i32 = 15;
pub const ID_EQ_UP1: i32 = 16;
pub const ID_EQ_UP3: i32 = 17;
pub const ID_EQ_RESET: i32 = 18;
pub const ID_EQ_PRESETS: i32 = 19;
pub const ID_FOLDERS: i32 = 20;
pub const ID_CLEAR_SEARCH: i32 = 21;
pub const ID_STREAMER: i32 = 22;
pub const ID_OPEN_FILE: i32 = 23;
/// List row `i` is reported as `ID_ITEM_BASE + i`.
pub const ID_ITEM_BASE: i32 = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ru,
    En,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Player,
    Library,
    Sound,
    Equalizer,
    EqPresets,
}

/// The one-line message under the controls.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Note {
    None,
    Loading,
    NoTrack,
    Empty,
    Denied,
    Unavailable,
    Deleted,
    CaptureUnavailable,
    Error(ErrorKind),
}

pub struct View<'a> {
    pub screen: Screen,
    pub lang: Lang,
    pub red: bool,
    pub title: &'a str,
    pub artist: &'a str,
    pub track_uri: Option<&'a str>,
    pub playing: bool,
    pub shuffle: bool,
    pub repeat: Repeat,
    pub note: Note,
    pub list_len: usize,
    pub folders: bool,
    pub streamer: bool,
    pub folder: Option<&'a str>,
    pub query: &'a str,
    pub mode: SoundMode,
    pub eq: EqSettings,
    /// The band the -3/-1/+1/+3 buttons act on.
    pub eq_sel: usize,
}

const RULE: &str = "------------------------";

fn clean(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

fn pick<'a>(lang: Lang, ru: &'a str, en: &'a str) -> &'a str {
    match lang {
        Lang::Ru => ru,
        Lang::En => en,
    }
}

pub fn note_text(note: Note, lang: Lang) -> String {
    let text = match note {
        Note::None => "",
        Note::Loading => pick(lang, "Сканирование музыки…", "Scanning music…"),
        Note::NoTrack => pick(lang, "Выберите трек в разделе МУЗЫКА", "Choose a track in MUSIC"),
        Note::Empty => pick(lang, "Музыка не найдена", "No music found"),
        Note::Denied => pick(
            lang,
            "Нет доступа к музыке. Нажмите ОБНОВИТЬ, чтобы повторить.",
            "No access to music. Press REFRESH to try again.",
        ),
        Note::Deleted => pick(lang, "Трек удалён с устройства", "Track deleted from device"),
        Note::Unavailable => pick(lang, "Файл недоступен", "File is not available"),
        Note::CaptureUnavailable => pick(lang, "Режим стримера недоступен (Android 10+)", "Streamer mode unavailable (Android 10+)"),
        Note::Error(kind) => match kind {
            ErrorKind::InvalidFd | ErrorKind::Io => pick(lang, "Файл недоступен", "File is not available"),
            ErrorKind::UnknownFormat => pick(lang, "Неизвестный формат", "Unknown format"),
            ErrorKind::NoAudio => pick(lang, "В файле нет звука", "No audio in the file"),
            ErrorKind::Unsupported => pick(lang, "Формат не поддерживается", "Format is not supported"),
            ErrorKind::Corrupt => pick(lang, "Файл повреждён", "File is damaged"),
            ErrorKind::OutputOpen | ErrorKind::OutputControl | ErrorKind::OutputWrite => {
                pick(lang, "Ошибка вывода звука", "Audio output error")
            }
            ErrorKind::Internal => pick(lang, "Внутренняя ошибка", "Internal error"),
        },
    };
    text.to_string()
}

/// Text of one list row: "Title — Artist"; missing pieces become "Unknown".
pub fn time_text(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}", s / 60, s % 60)
}

pub fn folder_text(name: &str, count: usize, lang: Lang) -> String {
    let name = if name.is_empty() { pick(lang, "Без папки", "Unknown folder") } else { name };
    format!("[+] {} ({})", clean(name), count)
}

pub fn item_text(track: &Track, lang: Lang) -> String {
    let unknown = pick(lang, "Неизвестно", "Unknown");
    let title = if track.title.is_empty() { unknown } else { track.title.as_str() };
    let artist = if track.artist.is_empty() { unknown } else { track.artist.as_str() };
    // One allocation for the visible row; normal metadata needs no second string.
    let mut row = String::with_capacity(title.len() + " — ".len() + artist.len());
    for part in [title, " — ", artist] {
        if part.contains(['\n', '\r']) {
            row.extend(part.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }));
        } else {
            row.push_str(part);
        }
    }
    row
}

/// Number of rows of the Sound list (the two modes).
pub const MODES: usize = 2;

pub fn mode_of(index: usize) -> SoundMode {
    if index == 0 {
        SoundMode::Gaming
    } else {
        SoundMode::Professional
    }
}

/// One row of the Sound list; the chosen mode is marked with `>`.
pub fn mode_row_text(index: usize, mode: SoundMode, lang: Lang) -> String {
    let name = if index == 0 {
        "Gaming - Symphonia lite"
    } else {
        pick(lang, "Профессиональный - ULTRA HD", "Professional - ULTRA HD")
    };
    let chosen = mode_of(index) == mode;
    format!("{} {}", if chosen { ">" } else { " " }, name)
}

/// Two short lines about the chosen mode. Nothing here promises more than the device allows.
fn mode_help(mode: SoundMode, lang: Lang) -> &'static str {
    match mode {
        SoundMode::Gaming => pick(
            lang,
            "Symphonia lite: общий вывод Android, float32 (резерв: I16). Приоритет — экономия батареи и CPU.",
            "Symphonia lite: Android shared output, float32 (I16 fallback). Prioritizes battery and CPU efficiency.",
        ),
        SoundMode::Professional => pick(
            lang,
            "ULTRA: f64 тракт для 16/24/32-bit PCM; I32 exclusive на частоте исходника — условие bit-perfect. DSP должен быть выключен. MD5 FLAC.",
            "ULTRA: f64 path for 16/24/32-bit PCM; source-rate exclusive I32 is required for bit-perfect. DSP must be off. FLAC MD5.",
        ),
    }
}

fn band_label(band: usize, lang: Lang) -> String {
    let hz = FREQS_HZ[band];
    if hz < 1000.0 {
        format!("{} {}", hz as u32, pick(lang, "Гц", "Hz"))
    } else {
        format!("{} {}", (hz / 1000.0) as u32, pick(lang, "кГц", "kHz"))
    }
}

/// One row of the equalizer list: `>  125 Hz   +3 dB`. The chosen band is marked with `>`.
pub fn eq_row_text(band: usize, gain: i8, chosen: bool, lang: Lang) -> String {
    let gain = if gain == 0 { "0".to_string() } else { format!("{:+}", gain) };
    format!(
        "{} {:>6}  {:>3} {}",
        if chosen { ">" } else { " " },
        band_label(band, lang),
        gain,
        pick(lang, "дБ", "dB")
    )
}

/// Number of built-in profiles shown in the lightweight preset picker.
pub const EQ_PRESETS: usize = EqPreset::ALL.len();

pub fn preset_name(preset: EqPreset, lang: Lang) -> &'static str {
    match (preset, lang) {
        (EqPreset::Flat, Lang::Ru) => "Плоский",
        (EqPreset::BassBoost, Lang::Ru) => "Усиление баса",
        (EqPreset::Pop, Lang::Ru) => "Поп",
        (EqPreset::Rock, Lang::Ru) => "Рок",
        (EqPreset::Electronic, Lang::Ru) => "Электроника",
        (EqPreset::Classical, Lang::Ru) => "Классика",
        (EqPreset::Jazz, Lang::Ru) => "Джаз",
        (EqPreset::Vocal, Lang::Ru) => "Вокал",
        (EqPreset::Acoustic, Lang::Ru) => "Акустика",
        (EqPreset::Podcast, Lang::Ru) => "Речь",
        (EqPreset::LoFi, Lang::Ru) => "Lo-Fi",
        (EqPreset::Punk, Lang::Ru) => "Панк",
        (EqPreset::DeepWave, Lang::Ru) => "Deep / Wave",
        (EqPreset::NightDrive, Lang::Ru) => "Night Drive 2.0",
        (EqPreset::Flat, Lang::En) => "Flat",
        (EqPreset::BassBoost, Lang::En) => "Bass boost",
        (EqPreset::Pop, Lang::En) => "Pop",
        (EqPreset::Rock, Lang::En) => "Rock",
        (EqPreset::Electronic, Lang::En) => "Electronic",
        (EqPreset::Classical, Lang::En) => "Classical",
        (EqPreset::Jazz, Lang::En) => "Jazz",
        (EqPreset::Vocal, Lang::En) => "Vocal",
        (EqPreset::Acoustic, Lang::En) => "Acoustic",
        (EqPreset::Podcast, Lang::En) => "Podcast",
        (EqPreset::LoFi, Lang::En) => "Lo-Fi",
        (EqPreset::Punk, Lang::En) => "Punk",
        (EqPreset::DeepWave, Lang::En) => "Deep / Wave",
        (EqPreset::NightDrive, Lang::En) => "Night Drive 2.0",
    }
}

pub fn active_preset_text(settings: EqSettings, lang: Lang) -> String {
    match EqPreset::from_settings(settings) {
        Some(preset) => preset_name(preset, lang).to_string(),
        None => pick(lang, "Пользовательский", "Custom").to_string(),
    }
}

pub fn preset_row_text(index: usize, active: Option<EqPreset>, lang: Lang) -> String {
    match EqPreset::from_index(index) {
        Some(preset) => format!(
            "{} {}",
            if active == Some(preset) { ">" } else { " " },
            preset_name(preset, lang)
        ),
        None => String::new(),
    }
}

pub fn render(v: &View) -> String {
    let lang = v.lang;
    let mut out = String::new();
    let mut line = |text: String| {
        out.push_str(&text);
        out.push('\n');
    };

    line(format!("S|{}", if v.red { "red" } else { "gray" }));
    line(format!("K|{}", if v.screen == Screen::Player { "player" } else { "library" }));
    line(format!("V|{}", match v.screen {
        Screen::Player => "player",
        Screen::Library => "music",
        Screen::Sound => "sound",
        Screen::Equalizer => "equalizer",
        Screen::EqPresets => "presets",
    }));
    line("T|BLACK WOOF".to_string());
    line(format!("T|{}", RULE));

    match v.screen {
        Screen::Player => {
            let dash = "—";
            let title = if v.title.is_empty() { dash } else { v.title };
            let artist = if v.artist.is_empty() { dash } else { v.artist };
            line(format!("T|{} {}", pick(lang, "Трек:", "Track:"), clean(title)));
            line(format!("T|{} {}", pick(lang, "Исполнитель:", "Artist:"), clean(artist)));
            line("P|".to_string());
            line("T|".to_string());
            line(format!(
                "H|{}|{}|{}|{}|{}|{}",
                ID_PREV,
                pick(lang, "[ ПРЕД ]", "[ PREV ]"),
                ID_PLAY_PAUSE,
                match (v.playing, lang) {
                    (true, Lang::Ru) => "[ ПАУЗА ]",
                    (true, Lang::En) => "[ PAUSE ]",
                    (false, Lang::Ru) => "[ ИГРАТЬ ]",
                    (false, Lang::En) => "[ PLAY ]",
                },
                ID_NEXT,
                pick(lang, "[ СЛЕД ]", "[ NEXT ]")
            ));
            line("T|".to_string());
            line(format!(
                "B|{}|{} {}",
                ID_SHUFFLE,
                pick(lang, "Перемешивание:", "Shuffle:"),
                match (v.shuffle, lang) {
                    (true, Lang::Ru) => "ВКЛ",
                    (true, Lang::En) => "ON",
                    (false, Lang::Ru) => "ВЫКЛ",
                    (false, Lang::En) => "OFF",
                }
            ));
            line(format!(
                "B|{}|{} {}",
                ID_REPEAT,
                pick(lang, "Повтор:", "Repeat:"),
                match (v.repeat, lang) {
                    (Repeat::Off, Lang::Ru) => "ВЫКЛ",
                    (Repeat::Off, Lang::En) => "OFF",
                    (Repeat::All, Lang::Ru) => "ВСЕ",
                    (Repeat::All, Lang::En) => "ALL",
                    (Repeat::One, Lang::Ru) => "ТРЕК",
                    (Repeat::One, Lang::En) => "ONE",
                }
            ));
            line(format!("B|{}|[ {}: {} ]", ID_STREAMER,
                pick(lang, "СТРИМЕР", "STREAMER"), u8::from(v.streamer)));
            line(format!("T|{}", RULE));
            line(format!(
                "H|{}|{}|{}|{}",
                ID_MUSIC,
                pick(lang, "[ МУЗЫКА ]", "[ MUSIC ]"),
                ID_SOUND,
                pick(lang, "[ ЗВУК ]", "[ SOUND ]")
            ));
            line(format!(
                "H|{}|{}|{}|{}",
                ID_LANG,
                "[ RU/EN ]",
                ID_RED,
                pick(lang, "[ КРАСНЫЙ ]", "[ RED ]")
            ));
            let note = note_text(v.note, lang);
            if !note.is_empty() {
                line("T|".to_string());
                line(format!("T|{}", note));
            }
            line(format!("T|{}", pick(lang, "Автор: DzekiWolf", "Created by DzekiWolf")));
            line("T|youtube.com/@dzekiwolf".to_string());
        }
        Screen::Library => {
            line(format!("A|{}|{}|[ {} ]", pick(lang, "МУЗЫКА", "MUSIC LIBRARY"),
                ID_OPEN_FILE, pick(lang, "ОТКРЫТЬ ФАЙЛ", "OPEN FILE")));
            line(format!("B|{}|[ {}: {} ]", ID_FOLDERS, pick(lang, "ПАПКИ", "FOLDERS"), u8::from(v.folders)));
            line(format!("Q|{}|{}", pick(lang, "ПОИСК", "SEARCH"), clean(v.query)));
            if !v.query.is_empty() {
                line(format!("B|{}|[ {} ]", ID_CLEAR_SEARCH, pick(lang, "СБРОС ПОИСКА", "CLEAR SEARCH")));
            }
            if let Some(folder) = v.folder {
                line(format!("T|{}", folder_text(folder, v.list_len, lang)));
            }
            line(format!("T|{}", RULE));
            let note = note_text(v.note, lang);
            if !note.is_empty() {
                line(format!("T|{}", note));
            }
            if v.list_len > 0 {
                line(format!("LIST|{}", v.list_len));
            } else if !v.query.is_empty() && v.note == Note::None {
                line(format!("T|{}", pick(lang, "Ничего не найдено", "No matches")));
            }
            line(format!("T|{}", RULE));
            line(format!(
                "H|{}|{}|{}|{}",
                ID_REFRESH,
                pick(lang, "[ ОБНОВИТЬ ]", "[ REFRESH ]"),
                ID_BACK,
                pick(lang, "[ НАЗАД ]", "[ BACK ]")
            ));
        }
        Screen::Sound => {
            let uri = v.track_uri.filter(|u| u.starts_with("content://") && !u.contains(['\n', '\r']))
                .unwrap_or("");
            let title = if uri.is_empty() { String::new() } else { clean(v.title).replace('|', " ") };
            line(format!("X|{}|{}|{}", pick(lang, "ru", "en"), title, uri));
            line(format!("T|{}", RULE));
            line(format!("LIST|{}", MODES));
            line(format!("T|{}", RULE));
            line(format!("T|{}", mode_help(v.mode, lang)));
            line(format!("T|{}", RULE));
            line(format!(
                "H|{}|{}|{}|{}",
                ID_EQ,
                pick(lang, "[ ЭКВАЛАЙЗЕР ]", "[ EQUALIZER ]"),
                ID_BACK,
                pick(lang, "[ НАЗАД ]", "[ BACK ]")
            ));
        }
        Screen::EqPresets => {
            line(format!("T|{}", pick(lang, "ПРЕСЕТЫ ЭКВАЛАЙЗЕРА", "EQUALIZER PRESETS")));
            line(format!("T|{} {}", pick(lang, "Текущий:", "Current:"), active_preset_text(v.eq, lang)));
            line(format!("T|{}", RULE));
            line(format!("LIST|{}", EQ_PRESETS));
            line(format!("T|{}", RULE));
            line(format!(
                "B|{}|{}",
                ID_BACK,
                pick(lang, "[ НАЗАД ]", "[ BACK ]")
            ));
        }
        Screen::Equalizer => {
            line(format!("T|{}", pick(lang, "ЭКВАЛАЙЗЕР", "EQUALIZER")));
            line(format!("T|{}", RULE));
            line(format!(
                "T|{} {}",
                pick(lang, "Профиль:", "Preset:"),
                active_preset_text(v.eq, lang)
            ));
            line(format!(
                "B|{}|{}",
                ID_EQ_PRESETS,
                pick(lang, "[ ПРЕСЕТЫ ]", "[ PRESETS ]")
            ));
            line(format!(
                "B|{}|{} {}",
                ID_EQ_TOGGLE,
                pick(lang, "Эквалайзер:", "Equalizer:"),
                match (v.eq.enabled, lang) {
                    (true, Lang::Ru) => "ВКЛ",
                    (true, Lang::En) => "ON",
                    (false, Lang::Ru) => "ВЫКЛ",
                    (false, Lang::En) => "OFF",
                }
            ));
            line(format!("LIST|{}", BANDS));
            line(format!("T|{}", RULE));
            line(format!(
                "H|{}|[ -3 ]|{}|[ -1 ]|{}|[ +1 ]|{}|[ +3 ]",
                ID_EQ_DOWN3, ID_EQ_DOWN1, ID_EQ_UP1, ID_EQ_UP3
            ));
            line(format!(
                "H|{}|{}|{}|{}",
                ID_EQ_RESET,
                pick(lang, "[ СБРОС ]", "[ RESET ]"),
                ID_BACK,
                pick(lang, "[ НАЗАД ]", "[ BACK ]")
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(screen: Screen, lang: Lang) -> View<'static> {
        View {
            screen,
            lang,
            red: false,
            title: "Song",
            artist: "Artist",
            track_uri: Some("content://media/external/audio/media/1"),
            playing: false,
            shuffle: false,
            repeat: Repeat::Off,
            note: Note::None,
            list_len: 3,
            folders: false,
            streamer: false,
            folder: None,
            query: "",
            mode: SoundMode::Gaming,
            eq: EqSettings::FLAT,
            eq_sel: 0,
        }
    }

    /// Java parses these lines without asking questions: a malformed one would crash the
    /// Activity. Every screen, both languages, every line must be well formed.
    #[test]
    fn every_screen_is_well_formed_for_the_java_renderer() {
        for screen in [Screen::Player, Screen::Library, Screen::Sound, Screen::Equalizer, Screen::EqPresets] {
            for lang in [Lang::Ru, Lang::En] {
                let text = render(&view(screen, lang));
                let mut lines = text.lines();
                assert!(matches!(lines.next(), Some("S|gray")));
                let key = lines.next().expect("K line");
                assert!(key == "K|player" || key == "K|library", "{key}");
                assert_eq!(key == "K|player", screen == Screen::Player);
                for line in lines {
                    let parts: Vec<&str> = line.split('|').collect();
                    match parts[0] {
                        "V" => {
                            assert_eq!(parts.len(), 2);
                            assert_eq!(parts[1], match screen {
                                Screen::Player => "player",
                                Screen::Library => "music",
                                Screen::Sound => "sound",
                                Screen::Equalizer => "equalizer",
                                Screen::EqPresets => "presets",
                            });
                        }
                        "X" => {
                            assert!(screen == Screen::Sound);
                            assert!(parts[3].starts_with("content://"));
                        }
                        "T" | "P" | "Q" => assert!(parts.len() >= 2, "{line}"),
                        "B" => {
                            assert!(parts.len() >= 3, "{line}");
                            assert!(parts[1].parse::<i32>().is_ok(), "{line}");
                        }
                        "A" => {
                            // Static heading followed by a right-aligned action.
                            assert_eq!(parts.len(), 4, "{line}");
                            assert!(!parts[1].is_empty());
                            assert!(parts[2].parse::<i32>().is_ok());
                            assert!(!parts[3].is_empty());
                        }
                        "H" => {
                            // id|text pairs after the tag: an even number of fields
                            assert!(parts.len() >= 3 && (parts.len() - 1).is_multiple_of(2), "{line}");
                            for pair in parts[1..].chunks(2) {
                                assert!(pair[0].parse::<i32>().is_ok(), "{line}");
                                assert!(!pair[1].is_empty(), "{line}");
                            }
                        }
                        "LIST" => {
                            assert_eq!(parts.len(), 2, "{line}");
                            assert!(parts[1].parse::<usize>().is_ok(), "{line}");
                        }
                        other => panic!("unknown line type {other:?} in {line:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn track_actions_only_in_sound_header_and_bound_to_the_rendered_uri() {
        for screen in [Screen::Player, Screen::Library, Screen::Equalizer, Screen::EqPresets] {
            assert!(!render(&view(screen, Lang::Ru)).contains("\nX|"));
        }
        let mut v = view(Screen::Sound, Lang::Ru);
        let sound = render(&v);
        assert!(sound.contains("\nX|ru|Song|content://media/external/audio/media/1\n"));
        assert!(sound.find("\nX|").unwrap() < sound.find("\nLIST|").unwrap());
        assert!(sound.contains(&format!("H|{}|[ ЭКВАЛАЙЗЕР ]|{}|[ НАЗАД ]", ID_EQ, ID_BACK)));
        v.lang = Lang::En;
        v.title = "A|B\nC";
        v.track_uri = Some("content://provider/document/a%7Cb");
        assert!(render(&v).contains("\nX|en|A B C|content://provider/document/a%7Cb\n"));
        for uri in [None, Some("file:///a"), Some("content://bad\nB|1")] {
            v.track_uri = uri;
            assert!(render(&v).contains("\nX|en||\n"));
        }
    }

    #[test]
    fn direct_file_picker_is_visible_only_in_music_in_both_languages() {
        for (lang, heading, label) in [(Lang::Ru, "МУЗЫКА", "ОТКРЫТЬ ФАЙЛ"),
            (Lang::En, "MUSIC LIBRARY", "OPEN FILE")] {
            let button = format!("A|{}|{}|[ {} ]", heading, ID_OPEN_FILE, label);
            let music = render(&view(Screen::Library, lang));
            assert!(music.lines().any(|line| line == button));
            assert!(!music.contains(&format!("B|{}|", ID_OPEN_FILE)));
            for screen in [Screen::Player, Screen::Sound, Screen::Equalizer, Screen::EqPresets] {
                assert!(!render(&view(screen, lang)).contains(&button));
            }
        }
    }

    #[test]
    fn streamer_and_inline_search_follow_text_protocol() {
        let mut v = view(Screen::Player, Lang::Ru);
        assert!(render(&v).contains("[ СТРИМЕР: 0 ]"));
        v.streamer = true;
        assert!(render(&v).contains("[ СТРИМЕР: 1 ]"));
        v.screen = Screen::Library;
        v.query = "Wolf|夜";
        assert!(render(&v).contains("Q|ПОИСК|Wolf|夜\n"));
    }

    #[test]
    fn row_text_preserves_unicode_and_flattens_line_breaks() {
        let track = Track { uri: "1".into(), title: "Волк\n🐺".into(), artist: "A\rB".into(), ..Track::default() };
        assert_eq!(item_text(&track, Lang::Ru), "Волк 🐺 — A B");
        let blank = Track { uri: "2".into(), title: String::new(), artist: String::new(), ..Track::default() };
        assert_eq!(item_text(&blank, Lang::En), "Unknown — Unknown");
    }

    #[test]
    fn lists_have_the_right_number_of_rows() {
        let sound = render(&view(Screen::Sound, Lang::En));
        assert!(sound.contains(&format!("\nLIST|{}\n", MODES)));
        let eq = render(&view(Screen::Equalizer, Lang::En));
        assert!(eq.contains(&format!("\nLIST|{}\n", BANDS)));
        assert!(eq.contains(&format!("B|{}|[ PRESETS ]", ID_EQ_PRESETS)));
        let presets = render(&view(Screen::EqPresets, Lang::En));
        assert!(presets.contains(&format!("\nLIST|{}\n", EQ_PRESETS)));
    }

    #[test]
    fn the_player_reaches_the_sound_screen() {
        for lang in [Lang::Ru, Lang::En] {
            let text = render(&view(Screen::Player, lang));
            assert!(text.contains(&format!("{}|", ID_SOUND)));
            assert!(text.contains(&format!("H|{}|", ID_MUSIC)));
        }
    }

    #[test]
    fn mode_rows_mark_the_chosen_mode() {
        assert_eq!(mode_row_text(0, SoundMode::Gaming, Lang::En), "> Gaming - Symphonia lite");
        assert_eq!(mode_row_text(1, SoundMode::Gaming, Lang::En), "  Professional - ULTRA HD");
        assert_eq!(mode_row_text(0, SoundMode::Professional, Lang::Ru), "  Gaming - Symphonia lite");
        assert_eq!(mode_row_text(1, SoundMode::Professional, Lang::Ru), "> Профессиональный - ULTRA HD");
        assert_eq!(mode_row_text(0, SoundMode::Gaming, Lang::Ru), "> Gaming - Symphonia lite");
        assert_eq!(mode_row_text(0, SoundMode::Professional, Lang::En), "  Gaming - Symphonia lite");
        assert_eq!(mode_of(0), SoundMode::Gaming);
        assert_eq!(mode_of(1), SoundMode::Professional);
    }

    #[test]
    fn preset_names_and_active_marker_are_localized() {
        assert_eq!(preset_row_text(0, Some(EqPreset::Flat), Lang::En), "> Flat");
        assert_eq!(preset_row_text(3, Some(EqPreset::Rock), Lang::En), "> Rock");
        assert_eq!(preset_row_text(9, Some(EqPreset::Rock), Lang::Ru), "  Речь");
        assert_eq!(preset_row_text(10, Some(EqPreset::LoFi), Lang::Ru), "> Lo-Fi");
        assert_eq!(preset_row_text(11, Some(EqPreset::Punk), Lang::Ru), "> Панк");
        assert_eq!(preset_row_text(11, Some(EqPreset::Punk), Lang::En), "> Punk");
        assert_eq!(preset_row_text(12, Some(EqPreset::DeepWave), Lang::En), "> Deep / Wave");
        assert_eq!(preset_row_text(12, Some(EqPreset::DeepWave), Lang::Ru), "> Deep / Wave");
        assert_eq!(preset_row_text(13, Some(EqPreset::NightDrive), Lang::Ru), "> Night Drive 2.0");
        assert_eq!(preset_row_text(13, Some(EqPreset::NightDrive), Lang::En), "> Night Drive 2.0");
        assert_eq!(active_preset_text(EqSettings::FLAT, Lang::En), "Flat");
        assert_eq!(
            active_preset_text(EqSettings { enabled: true, gains: [0, 0, 0, 0, 0, 1, 0, 0, 0, 0] }, Lang::En),
            "Custom"
        );
    }

    #[test]
    fn equalizer_rows_line_up() {
        assert_eq!(eq_row_text(0, 0, false, Lang::En), "   31 Hz    0 dB");
        assert_eq!(eq_row_text(2, 3, true, Lang::En), "> 125 Hz   +3 dB");
        assert_eq!(eq_row_text(5, -12, false, Lang::En), "   1 kHz  -12 dB");
        assert_eq!(eq_row_text(9, 12, true, Lang::Ru), "> 16 кГц  +12 дБ");
        // every row is as wide as every other (monospace font)
        let widths: Vec<usize> = (0..BANDS)
            .flat_map(|b| [-12i8, 0, 7].map(move |g| eq_row_text(b, g, b == 3, Lang::En).chars().count()))
            .collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{widths:?}");
    }
}
