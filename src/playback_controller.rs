//! The playback controller: the one place where the queue, the engine, the saved state, the
//! text screen and the system media controls come together. Rust decides everything here;
//! the Java side only runs the platform calls listed in `Platform` and reports user input.
//!
//! Locking rule: the `core` lock is never held while `Engine::play_at` runs (it joins the
//! previous playback thread, which may be waiting for this very lock inside the observer).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::audio_engine::{Engine, State};
use crate::decoder::TrackTags;
use std::collections::BTreeMap;
use crate::equalizer::{EqPreset, BANDS};
use crate::error::ErrorKind;
use std::fs::File;
use crate::media_session;
use crate::playlist::{Playlist, Track};
use crate::storage::{self, Last, Settings};
use crate::ui::{
    self, Lang, Note, Screen, View, ID_BACK, ID_EQ, ID_EQ_DOWN1, ID_EQ_DOWN3, ID_EQ_PRESETS,
    ID_EQ_RESET, ID_EQ_TOGGLE, ID_EQ_UP1, ID_EQ_UP3, ID_ITEM_BASE, ID_LANG, ID_MUSIC, ID_NEXT,
    ID_PLAY_PAUSE, ID_PREV, ID_RED, ID_REFRESH, ID_REPEAT, ID_SHUFFLE, ID_SOUND, EQ_PRESETS, MODES,
    ID_FOLDERS, ID_CLEAR_SEARCH, ID_STREAMER, ID_OPEN_FILE,
};

/// Effects returned to Java: things only an Activity or Service can do.
pub const EFFECT_START_SERVICE: i32 = 1;
pub const EFFECT_REQUEST_PERMISSION: i32 = 2;
pub const EFFECT_OPEN_FILE: i32 = 4;

/// Commands from the system media controls and the notification.
pub const CMD_PLAY: i32 = 1;
pub const CMD_PAUSE: i32 = 2;
pub const CMD_TOGGLE: i32 = 3;
pub const CMD_NEXT: i32 = 4;
pub const CMD_PREVIOUS: i32 = 5;
pub const CMD_STOP: i32 = 6;
/// Read-only query for Quick Settings. The result is a TILE_* value, not an effect mask.
pub const CMD_TILE_STATE: i32 = 7;
/// One delayed check after a manual background pause. No periodic timer.
pub const CMD_RELEASE_PAUSED: i32 = 8;
const TILE_NO_TRACK: i32 = 0;
const TILE_READY: i32 = 1;
const TILE_PLAYING: i32 = 2;
const TILE_PAUSED: i32 = 3;

/// Audio focus changes: the Android values, plus "the request was refused".
pub const FOCUS_GAIN: i32 = 1;
pub const FOCUS_LOSS: i32 = -1;
pub const FOCUS_LOSS_TRANSIENT: i32 = -2;
pub const FOCUS_CAN_DUCK: i32 = -3;
pub const FOCUS_DENIED: i32 = 100;
/// Synchronous request result delivered asynchronously by the Java service.
pub const FOCUS_GRANTED: i32 = 101;

/// Volume while another app is speaking briefly (ducking).
const DUCK_GAIN: f32 = 0.3;

/// What the platform side (Java) can do for Rust. Every call is best effort: failures must
/// never disturb playback. None of them may call back into Rust synchronously.
pub trait Platform: Send + Sync {
    /// Opens `uri` for reading and returns the owned file. No raw descriptors leave JNI.
    fn open_file(&self, uri: &str) -> Option<File>;
    /// One query on the library worker. `None` if any batch failed.
    fn query_tracks(&self) -> Option<Vec<Track>>;
    fn has_audio_permission(&self) -> bool;
    fn display_name(&self, uri: &str) -> Option<String>;
    fn duration_ms(&self, _uri: &str) -> u64 { 0 }
    fn set_streamer(&self, _enabled: bool) -> bool { false }
    fn show_session(&self, state: i32, title: &str, artist: &str, actions: i32);
    fn stop_service(&self);
    fn request_focus(&self);
    /// Android must acknowledge focus before an unpaused track may emit PCM.
    fn requires_focus_grant(&self) -> bool { false }
    fn abandon_focus(&self);
    fn ui_changed(&self);
}

/// Work the caller must do after the observer returns (on another thread).
pub enum Followup {
    Advance,
}

#[derive(Clone)]
enum LibraryRow { Track(usize), Folder(String, usize) }

struct Core {
    dir: Option<PathBuf>,
    playlist: Playlist,
    current: Option<Track>,
    /// Where to start `current` when Play is pressed (restored position).
    restore_ms: u64,
    screen: Screen,
    lang: Lang,
    red: bool,
    note: Note,
    /// Paused by a short audio focus loss, so it resumes by itself when focus returns.
    auto_paused: bool,
    focus_pending: bool,
    /// The session controls remain paused after releasing the decoder and device.
    parked: bool,
    /// The equalizer band the -3/-1/+1/+3 buttons act on.
    eq_sel: usize,
    library_loading: bool,
    deleted_during_scan: Vec<String>,
    library_note: Note,
    library_loaded: bool,
    folders: bool,
    streamer: bool,
    folder: Option<String>,
    query: String,
    visible: Vec<LibraryRow>,
    visible_dirty: bool,
    saved_settings: Settings,
    saved_last: Option<Last>,
    metadata_dirty_uri: Option<String>,
}

#[derive(Default)]
struct Outcome {
    start: Option<(Track, u64)>,
    effects: i32,
    /// The track is restarted only to apply another sound mode and was paused: pause it again.
    pause_after: bool,
    reconfigure: bool,
}

pub struct Controller {
    engine: Engine,
    platform: Arc<dyn Platform>,
    core: Arc<Mutex<Core>>,
    // Serialize selection + replacement, not the audio worker or its observers.
    commands: Mutex<()>,
}

impl Controller {
    pub fn new(engine: Engine, platform: Arc<dyn Platform>) -> Controller {
        let core = Arc::new(Mutex::new(Core {
                dir: None,
                playlist: Playlist::new(),
                current: None,
                restore_ms: 0,
                screen: Screen::Player,
                lang: Lang::Ru,
                red: false,
                note: Note::None,
                auto_paused: false,
                focus_pending: false,
                parked: false,
                eq_sel: 0,
                library_loading: false,
                deleted_during_scan: Vec::new(),
                library_note: Note::None,
                library_loaded: false,
                folders: false,
                streamer: false,
                folder: None,
                query: String::new(),
                visible: Vec::new(),
                visible_dirty: false,
                saved_settings: Settings::default(),
                saved_last: None,
                metadata_dirty_uri: None,
            }));
        let metadata_core = Arc::clone(&core);
        let metadata_platform = Arc::clone(&platform);
        engine.set_metadata_observer(Arc::new(move |uri, tags| {
            let changed = {
                let mut core = metadata_core.lock().unwrap_or_else(|e| e.into_inner());
                Self::apply_tags(&mut core, uri, &tags)
            };
            if changed { metadata_platform.ui_changed(); }
        }));
        Controller { engine, platform, core, commands: Mutex::new(()) }
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Once per process: remembers where the saved state lives and restores the last track and
    /// position. Nothing starts playing by itself.
    pub fn init(&self, dir: &str) {
        let mut core = self.core();
        if core.dir.is_some() {
            return;
        }
        let dir = PathBuf::from(dir);
        if let Some(last) = storage::load(&dir) {
            core.saved_last = Some(last.clone());
            core.current = Some(Track { uri: last.uri, title: last.title, artist: last.artist, ..Track::default() });
            core.restore_ms = last.position_ms;
        }
        let settings = storage::load_settings(&dir).unwrap_or_default();
        core.lang = if settings.english { Lang::En } else { Lang::Ru };
        core.red = settings.red;
        self.engine.set_mode(settings.mode);
        self.engine.eq().restore(settings.eq);
        core.playlist.set_shuffle(settings.shuffle);
        core.playlist.set_repeat(settings.repeat);
        core.saved_settings = settings;
        core.dir = Some(dir);
    }

    // ---- input from the screen ---------------------------------------------------------

    /// A button or list row was pressed. Returns effects for Java.
    pub fn click(&self, id: i32) -> i32 {
        let _command = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        if id == ID_STREAMER { return self.toggle_streamer(); }
        let mut out = Outcome::default();
        {
            let mut core = self.core();
            match id {
                ID_PREV => out.start = Self::step(&mut core, false),
                ID_PLAY_PAUSE => out = self.toggle(&mut core),
                ID_NEXT => out.start = Self::step(&mut core, true),
                ID_SHUFFLE => {
                    let on = !core.playlist.shuffle();
                    core.playlist.set_shuffle(on);
                }
                ID_REPEAT => core.playlist.cycle_repeat(),
                ID_MUSIC | ID_REFRESH => out.effects = self.open_library(&mut core, id == ID_REFRESH),
                ID_OPEN_FILE if core.screen == Screen::Library => out.effects = EFFECT_OPEN_FILE,
                ID_FOLDERS if core.screen == Screen::Library => {
                    core.folders = !core.folders;
                    core.folder = None;
                    Self::rebuild_visible(&mut core);
                }
                ID_CLEAR_SEARCH if core.screen == Screen::Library => {
                    core.query.clear();
                    Self::rebuild_visible(&mut core);
                }
                ID_BACK => {
                    if core.screen == Screen::Library && core.folder.is_some() {
                        core.folder = None;
                        Self::rebuild_visible(&mut core);
                    } else {
                        core.screen = match core.screen {
                            Screen::EqPresets => Screen::Equalizer,
                            Screen::Equalizer => Screen::Sound,
                            _ => Screen::Player,
                        };
                    }
                }
                ID_SOUND => core.screen = Screen::Sound,
                ID_EQ => core.screen = Screen::Equalizer,
                ID_EQ_PRESETS => core.screen = Screen::EqPresets,
                ID_EQ_TOGGLE => self.engine.eq().toggle(),
                ID_EQ_DOWN3 => self.engine.eq().adjust(core.eq_sel, -3),
                ID_EQ_DOWN1 => self.engine.eq().adjust(core.eq_sel, -1),
                ID_EQ_UP1 => self.engine.eq().adjust(core.eq_sel, 1),
                ID_EQ_UP3 => self.engine.eq().adjust(core.eq_sel, 3),
                ID_EQ_RESET => self.engine.eq().reset(),
                ID_LANG => {
                    core.lang = match core.lang {
                        Lang::Ru => Lang::En,
                        Lang::En => Lang::Ru,
                    }
                }
                ID_RED => core.red = !core.red,
                i if i >= ID_ITEM_BASE => {
                    let row = (i - ID_ITEM_BASE) as usize;
                    match core.screen {
                        Screen::Equalizer if row < BANDS => core.eq_sel = row,
                        Screen::Equalizer => {},
                        Screen::EqPresets => {
                            if let Some(preset) = EqPreset::from_index(row) {
                                self.engine.eq().apply_preset(preset);
                            }
                            core.screen = Screen::Equalizer;
                        }
                        Screen::Sound if row < MODES => out = self.choose_mode(&mut core, row),
                        Screen::Sound => {},
                        Screen::Library if core.library_loading || core.library_note == Note::Denied => {},
                        Screen::Library => {
                            if Self::filtered(&core) {
                                match core.visible.get(row).cloned() {
                                    Some(LibraryRow::Track(index)) => out.start = Self::select(&mut core, index),
                                    Some(LibraryRow::Folder(folder, _)) => {
                                        core.folder = Some(folder);
                                        Self::rebuild_visible(&mut core);
                                    }
                                    None => {}
                                }
                            } else {
                                out.start = Self::select(&mut core, row);
                            }
                        }
                        Screen::Player => {},
                    }
                }
                _ => {}
            }
            self.save_settings_if_changed(&mut core);
        }
        let mut effects = out.effects;
        if let Some((track, at)) = out.start {
            if out.reconfigure {
                // Drop the previous path even if the replacement URI cannot be opened.
                // In particular, Gaming must never leave an old ULTRA callback running.
                self.engine.close_for_reconfigure();
            }
            let started = self.start_with_pause(track, at, out.pause_after);
            if out.reconfigure && started == 0 {
                self.platform.stop_service();
                self.platform.abandon_focus();
            }
            effects |= started;
        }
        self.platform.ui_changed();
        effects
    }

    /// The audio permission dialog was answered.
    pub fn permission_result(&self, granted: bool) {
        {
            let mut core = self.core();
            if granted {
                // A startup grant must not scan the library or open an audio file.
                // Only a visible library that requested permission needs the worker now.
                if core.screen == Screen::Library {
                    self.load_library(&mut core);
                }
            } else {
                core.library_note = Note::Denied;
                core.library_loaded = false;
                core.visible = Vec::new();
            }
        }
        self.platform.ui_changed();
    }

    /// Open an audio URI from Android ACTION_VIEW or the in-app document picker.
    pub fn open_external(&self, uri: &str) -> i32 {
        let _command = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        let title = self.platform.display_name(uri).map(|n| strip_extension(&n)).unwrap_or_default();
        let track = Track { uri: uri.to_string(), title, ..Track::default() };
        {
            let mut core = self.core();
            core.current = Some(track.clone());
            core.screen = Screen::Player;
        }
        let effects = self.start(track, 0);
        self.platform.ui_changed();
        effects
    }

    /// Android confirmed physical deletion, not merely permission to attempt it.
    /// Serialize with Next/Previous and stop only if the deleted URI is still selected.
    pub fn track_deleted(&self, uri: &str, alias: &str) {
        if uri.is_empty() { return; }
        let _command = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        let matches = |value: &str| value == uri || (!alias.is_empty() && value == alias);
        let stop = {
            let mut core = self.core();
            if core.library_loading {
                core.deleted_during_scan.push(uri.to_owned());
                if !alias.is_empty() { core.deleted_during_scan.push(alias.to_owned()); }
            }
            core.playlist.remove_uris(uri, alias);
            let stop = core.current.as_ref().is_some_and(|t| matches(&t.uri));
            if stop {
                core.current = None;
                core.restore_ms = 0;
                core.parked = false;
                core.auto_paused = false;
                core.focus_pending = false;
                core.metadata_dirty_uri = None;
                core.note = Note::Deleted;
            }
            if core.saved_last.as_ref().is_some_and(|last| matches(&last.uri)) {
                if let Some(dir) = core.dir.as_deref() {
                    let _ = storage::clear_last(dir);
                }
                core.saved_last = None;
            }
            if !core.library_loading && core.library_loaded {
                core.library_note = if core.playlist.is_empty() { Note::Empty } else { Note::None };
            }
            Self::rebuild_visible(&mut core);
            stop
        };
        if stop {
            // Join outside the core lock. The decoder may still be holding an open FD
            // to the unlinked file. EOF cannot restart it after current has been cleared.
            self.engine.close_for_reconfigure();
            self.platform.stop_service();
            self.platform.abandon_focus();
        }
        self.platform.ui_changed();
    }

    /// A command from the notification, the lock screen or a headset button.
    pub fn command(&self, cmd: i32) -> i32 {
        if cmd == CMD_TILE_STATE {
            let core = self.core();
            return match self.engine.state().0 {
                State::Playing | State::Opening => TILE_PLAYING,
                State::Paused => TILE_PAUSED,
                State::Idle if core.parked => TILE_PAUSED,
                _ if core.current.is_some() => TILE_READY,
                _ => TILE_NO_TRACK,
            };
        }
        let _command = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        if cmd == CMD_RELEASE_PAUSED {
            self.release_paused();
            return 0;
        }
        let mut out = Outcome::default();
        {
            let mut core = self.core();
            match cmd {
                CMD_PLAY => {
                    if !core.focus_pending && (!matches!(self.engine.state().0, State::Playing | State::Opening)
                        || self.engine.pause_requested()) {
                        out = self.toggle(&mut core);
                    }
                }
                CMD_PAUSE => {
                    core.auto_paused = false;
                    core.focus_pending = false;
                    self.engine.pause();
                }
                CMD_TOGGLE => out = self.toggle(&mut core),
                CMD_NEXT => out.start = Self::step(&mut core, true),
                CMD_PREVIOUS => out.start = Self::step(&mut core, false),
                CMD_STOP => {
                    core.auto_paused = false;
                    core.focus_pending = false;
                    core.parked = false;
                    self.engine.stop();
                    // A queued EOF follow-up is now cancelled. No further event will
                    // arrive if the worker had already published its final state.
                    if !self.engine.state().0.is_active() {
                        self.platform.stop_service();
                        self.platform.abandon_focus();
                    }
                }
                _ => {}
            }
        }
        let mut effects = out.effects;
        if let Some((track, at)) = out.start {
            effects |= self.start(track, at);
        }
        self.platform.ui_changed();
        effects
    }

    /// Under the command lock, recheck after the Java grace period. The worker
    /// must be asleep, and no granted focus event may be about to resume it.
    fn release_paused(&self) {
        {
            let mut core = self.core();
            if core.auto_paused || core.focus_pending || core.current.is_none()
                || self.engine.state().0 != State::Paused || !self.engine.pause_requested() {
                return;
            }
            let pos = self.engine.position_ms();
            core.restore_ms = pos;
            core.parked = true;
            self.save(&mut core, pos);
        }
        self.engine.close_for_reconfigure();
        self.platform.abandon_focus();
    }

    /// The audio focus changed (or the request was refused). Rust decides what that means.
    pub fn on_focus(&self, change: i32) {
        let mut core = self.core();
        match change {
            FOCUS_GAIN | FOCUS_GRANTED => {
                self.engine.set_gain(1.0);
                if core.auto_paused || core.focus_pending {
                    core.auto_paused = false;
                    core.focus_pending = false;
                    if self.engine.state().0.is_active() { self.engine.resume(); }
                }
            }
            FOCUS_LOSS => {
                core.auto_paused = false;
                core.focus_pending = false;
                self.engine.set_gain(1.0);
                self.engine.pause();
                self.platform.abandon_focus();
            }
            FOCUS_LOSS_TRANSIENT => {
                self.engine.set_gain(1.0);
                if core.focus_pending {
                    core.focus_pending = false;
                    core.auto_paused = true;
                }
                if matches!(self.engine.state().0, State::Playing | State::Opening)
                    && !self.engine.pause_requested() {
                    core.auto_paused = true;
                    self.engine.pause();
                }
            }
            FOCUS_CAN_DUCK => self.engine.set_gain(DUCK_GAIN),
            FOCUS_DENIED => {
                core.auto_paused = false;
                core.focus_pending = false;
                self.engine.set_gain(1.0);
                self.engine.pause();
            }
            _ => {}
        }
    }

    // ---- events from the engine ---------------------------------------------------------

    /// The engine changed state (runs on the playback thread, after the file is closed for
    /// final states). Returns work to do on another thread: starting the next track here
    /// would join the very thread that is calling.
    pub fn on_engine_event(&self, state: State, error: Option<ErrorKind>) -> Option<Followup> {
        let mut followup = None;
        {
            let mut core = self.core();
            // The selected URI can change before the old worker is silenced/joined.
            // Never save the old worker's position or advance the new queue entry.
            if !core.current.as_ref().is_some_and(|t| self.engine.session_matches(&t.uri, state)) {
                return None;
            }
            if matches!(state, State::Ended | State::Stopped | State::Failed) {
                core.focus_pending = false;
                core.auto_paused = false;
            }
            match state {
                State::Playing => {
                    if core.metadata_dirty_uri.as_deref().is_some_and(|uri|
                        core.current.as_ref().is_some_and(|t| t.uri == uri)) {
                        self.save(&mut core, self.engine.position_ms());
                        core.metadata_dirty_uri = None;
                    }
                    self.push_session(&core, state);
                }
                State::Paused => {
                    let pos = self.engine.position_ms();
                    self.save(&mut core, pos);
                    self.push_session(&core, state);
                }
                State::Ended => {
                    core.restore_ms = 0;
                    self.save(&mut core, 0);
                    let same = match (&core.current, core.playlist.current()) {
                        (Some(a), Some(b)) => a.uri == b.uri,
                        _ => false,
                    };
                    if same && core.playlist.can_advance_after_end() {
                        followup = Some(Followup::Advance);
                    } else {
                        self.platform.stop_service();
                        self.platform.abandon_focus();
                    }
                }
                State::Stopped => {
                    let pos = self.engine.position_ms();
                    core.restore_ms = pos;
                    self.save(&mut core, pos);
                    self.platform.stop_service();
                    self.platform.abandon_focus();
                }
                State::Failed => {
                    core.note = Note::Error(error.unwrap_or(ErrorKind::Internal));
                    self.platform.stop_service();
                    self.platform.abandon_focus();
                }
                State::Idle | State::Opening => {}
            }
        }
        self.platform.ui_changed();
        followup
    }

    /// Plays the next track after one ended by itself (runs on its own short-lived thread).
    pub fn advance(&self) {
        let _command = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        let next = {
            let mut core = self.core();
            // A manual command may have replaced the ended track before this thread ran.
            if !core.current.as_ref().is_some_and(|t| self.engine.session_matches(&t.uri, State::Ended))
                || core.current.as_ref().map(|t| &t.uri) != core.playlist.current().map(|t| &t.uri) {
                return;
            }
            let next = core.playlist.advance(true).cloned();
            if let Some(track) = &next {
                core.current = Some(track.clone());
            }
            next
        };
        match next {
            Some(track) => {
                self.start(track, 0);
            }
            None => {
                self.platform.stop_service();
                self.platform.abandon_focus();
            }
        }
        self.platform.ui_changed();
    }

    /// The service started (or restarted): hand it the current picture. False if nothing is
    /// playing, so the service has no reason to run.
    pub fn service_ready(&self) -> bool {
        let core = self.core();
        if core.parked {
            self.push_session(&core, State::Paused);
            return true;
        }
        let state = self.engine.state().0;
        if !state.is_active() {
            return false;
        }
        self.push_session(&core, state);
        // A service restart must not request focus for a manually paused track.
        if core.focus_pending || (!self.engine.pause_requested() && state != State::Paused) {
            self.platform.request_focus();
        }
        true
    }

    /// Clean close: remember where we are.
    pub fn save_now(&self) {
        let mut core = self.core();
        let pos = self.position(&core);
        self.save(&mut core, pos);
    }

    pub fn shutdown(&self) {
        let _command = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut core = self.core();
            core.library_note = Note::None;
            core.focus_pending = false;
            core.auto_paused = false;
            core.parked = false;
            core.restore_ms = self.position(&core);
            let pos = core.restore_ms;
            self.save(&mut core, pos);
        }
        // Do not hold core: a worker may be reporting tags or its last state.
        self.engine.shutdown();
        self.platform.ui_changed();
    }

    // ---- what the screen shows ----------------------------------------------------------

    pub fn screen(&self) -> String {
        let state = self.engine.state().0;
        let core = self.core();
        let (title, artist) = match &core.current {
            Some(t) => (t.title.as_str(), t.artist.as_str()),
            None => ("", ""),
        };
        ui::render(&View {
            screen: core.screen,
            lang: core.lang,
            red: core.red,
            title,
            artist,
            track_uri: core.current.as_ref().map(|t| t.uri.as_str()),
            playing: state == State::Playing,
            shuffle: core.playlist.shuffle(),
            repeat: core.playlist.repeat(),
            note: if core.screen == Screen::Library { core.library_note } else { core.note },
            list_len: Self::rows(&core),
            folders: core.folders,
            streamer: core.streamer,
            folder: core.folder.as_deref(),
            query: &core.query,
            mode: self.engine.mode(),
            eq: self.engine.eq().get(),
            eq_sel: core.eq_sel,
        })
    }

    /// Row `index` of the list on the current screen (tracks, the two sound modes or the
    /// equalizer bands).
    pub fn item(&self, index: usize) -> String {
        let core = self.core();
        match core.screen {
            Screen::Sound if index < MODES => {
                ui::mode_row_text(index, self.engine.mode(), core.lang)
            }
            Screen::Equalizer if index < BANDS => {
                let gain = self.engine.eq().get().gains[index];
                ui::eq_row_text(index, gain, index == core.eq_sel, core.lang)
            }
            Screen::EqPresets if index < EQ_PRESETS => {
                ui::preset_row_text(
                    index,
                    EqPreset::from_settings(self.engine.eq().get()),
                    core.lang,
                )
            }
            Screen::Library if core.library_loading || core.library_note == Note::Denied => String::new(),
            Screen::Library if Self::filtered(&core) => match core.visible.get(index) {
                Some(LibraryRow::Track(i)) => core.playlist.track(*i).map(|t| ui::item_text(t, core.lang)).unwrap_or_default(),
                Some(LibraryRow::Folder(name, count)) => ui::folder_text(name, *count, core.lang),
                None => String::new(),
            },
            Screen::Player | Screen::Library => match core.playlist.track(index) {
                Some(track) => ui::item_text(track, core.lang),
                None => String::new(),
            },
            _ => String::new(),
        }
    }

    pub fn item_count(&self) -> usize {
        Self::rows(&self.core())
    }

    fn rows(core: &Core) -> usize {
        match core.screen {
            Screen::Sound => MODES,
            Screen::Equalizer => BANDS,
            Screen::EqPresets => EQ_PRESETS,
            Screen::Library if core.library_loading || core.library_note == Note::Denied => 0,
            Screen::Library if Self::filtered(core) => core.visible.len(),
            Screen::Player | Screen::Library => core.playlist.len(),
        }
    }

    /// Session-only. Recreate the current stream so the policy also applies mid-track.
    /// If re-opening fails, never keep the old unprotected stream running.
    fn toggle_streamer(&self) -> i32 {
        let restart = {
            let mut core = self.core();
            let enabled = !core.streamer;
            if !self.platform.set_streamer(enabled) {
                core.note = Note::CaptureUnavailable;
                drop(core);
                self.platform.ui_changed();
                return 0;
            }
            core.streamer = enabled;
            core.note = Note::None;
            let state = self.engine.state().0;
            if state.is_active() {
                let at = self.position(&core);
                core.restore_ms = at;
                core.current.clone().map(|track| (track, at, ((state == State::Paused || self.engine.pause_requested()) && !core.focus_pending) || core.auto_paused))
            } else { None }
        };
        let mut effects = 0;
        if let Some((track, at, paused)) = restart {
            self.engine.close_for_reconfigure();
            effects = self.start_with_pause(track, at, paused);
            if effects == 0 {
                self.platform.stop_service();
                self.platform.abandon_focus();
            }
        }
        self.platform.ui_changed();
        effects
    }

    fn filtered(core: &Core) -> bool {
        core.folders || !core.query.is_empty()
    }

    // Only explicit UI input or a completed library query builds this view. The playback
    // queue itself never changes when filtering, and the unfiltered list needs no index array.
    fn rebuild_visible(core: &mut Core) {
        core.visible_dirty = false;
        core.visible = Vec::new();
        if !Self::filtered(core) || core.library_loading { return; }
        let key = search_key(&core.query);
        let tokens: Vec<&str> = key.split_whitespace().collect();
        let mut groups: BTreeMap<&str, usize> = BTreeMap::new();
        let mut haystack = String::new();
        for i in 0..core.playlist.len() {
            let Some(track) = core.playlist.track(i) else { continue };
            if !tokens.is_empty() {
                // Match all words across title, artist, filename and artist/folder path.
                // Searching always shows actual tracks, never only their containing folders.
                haystack.clear();
                for field in [&track.title, &track.artist, &track.file_name, &track.folder] {
                    append_search_key(&mut haystack, field);
                    haystack.push(' ');
                }
                if !tokens.iter().all(|token| haystack.contains(token)) { continue; }
            }
            if core.folders && core.query.is_empty() {
                if let Some(folder) = &core.folder {
                    if &track.folder != folder { continue; }
                } else {
                    *groups.entry(&track.folder).or_default() += 1;
                    continue;
                }
            }
            core.visible.push(LibraryRow::Track(i));
        }
        core.visible.extend(groups.into_iter().map(|(name, count)| LibraryRow::Folder(name.to_owned(), count)));
    }

    pub fn search(&self, query: &str) {
        {
            let mut core = self.core();
            if core.screen != Screen::Library { return; }
            let query: String = query.trim().chars().take(256).collect();
            if core.query == query { return; }
            core.query = query;
            core.folder = None;
            Self::rebuild_visible(&mut core);
        }
        self.platform.ui_changed();
    }

    /// Read only, no disk access. Used by the visible player and on demand to validate Sound actions.
    pub fn progress(&self) -> String {
        let core = self.core();
        if !matches!(core.screen, Screen::Player | Screen::Sound) { return String::new(); }
        let Some(track) = &core.current else { return String::new(); };
        let duration = track.duration_ms;
        let state = self.engine.state().0;
        let pos = if duration > 0 { self.position(&core).min(duration) } else { self.position(&core) };
        let fraction = if duration == 0 { 0 } else { pos.saturating_mul(1000) / duration };
        format!("{}|{}|{}|{}|{}|{}", fraction, u8::from(duration > 0),
            u8::from(matches!(state, State::Playing | State::Opening)), ui::time_text(pos),
            if duration == 0 { "--:--".into() } else { ui::time_text(duration) }, track.uri)
    }

    /// Commit a single seek on release. Unknown duration and stale track gestures are ignored.
    pub fn seek(&self, uri: &str, fraction: i32) -> i32 {
        let _command = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        let (track, at, paused) = {
            let mut core = self.core();
            if core.screen != Screen::Player || !(0..=1000).contains(&fraction) { return 0; }
            let Some(track) = core.current.clone() else { return 0; };
            if track.uri != uri || track.duration_ms == 0 { return 0; }
            let at = (track.duration_ms.saturating_mul(fraction as u64) / 1000).min(track.duration_ms.saturating_sub(1));
            let state = self.engine.state().0;
            if !state.is_active() {
                core.restore_ms = at;
                self.save(&mut core, at);
                drop(core);
                self.platform.ui_changed();
                return 0;
            }
            (track, at, (state == State::Paused || self.engine.pause_requested()) && !core.focus_pending)
        };
        let effects = self.start_with_pause(track, at, paused);
        self.platform.ui_changed();
        effects
    }

    // ---- internals ---------------------------------------------------------------------

    fn toggle(&self, core: &mut Core) -> Outcome {
        match self.engine.state().0 {
            State::Playing | State::Opening if !self.engine.pause_requested() || core.focus_pending => {
                core.auto_paused = false;
                core.focus_pending = false;
                self.engine.pause();
                Outcome::default()
            }
            State::Paused if core.focus_pending => {
                core.focus_pending = false;
                core.auto_paused = false;
                self.engine.pause();
                Outcome::default()
            }
            State::Paused | State::Opening | State::Playing => {
                core.auto_paused = false;
                core.focus_pending = self.platform.requires_focus_grant();
                self.platform.request_focus();
                if !core.focus_pending { self.engine.resume(); }
                Outcome::default()
            }
            _ => match core.current.clone() {
                Some(track) => Outcome { start: Some((track, core.restore_ms)), ..Outcome::default() },
                None => {
                    core.note = Note::NoTrack;
                    Outcome::default()
                }
            },
        }
    }

    /// A row of the Sound list was pressed. A track that is playing (or paused) is restarted at
    /// the same place so the new path is heard at once; a paused one stays paused.
    fn choose_mode(&self, core: &mut Core, row: usize) -> Outcome {
        let mode = ui::mode_of(row);
        if mode == self.engine.mode() {
            return Outcome::default();
        }
        self.engine.set_mode(mode);
        let state = self.engine.state().0;
        match (&core.current, state) {
            (Some(track), State::Opening | State::Playing | State::Paused) => {
                let track = track.clone();
                let at = self.engine.position_ms();
                core.restore_ms = at;
                Outcome {
                    start: Some((track, at)),
                    pause_after: (state == State::Paused || self.engine.pause_requested()) && !core.focus_pending,
                    reconfigure: true,
                    ..Outcome::default()
                }
            }
            _ => Outcome::default(),
        }
    }

    fn step(core: &mut Core, forward: bool) -> Option<(Track, u64)> {
        let next = if forward {
            core.playlist.advance(false).cloned()
        } else {
            core.playlist.previous().cloned()
        };
        let track = next?;
        core.current = Some(track.clone());
        Some((track, 0))
    }

    fn select(core: &mut Core, index: usize) -> Option<(Track, u64)> {
        let track = core.playlist.select(index)?.clone();
        core.current = Some(track.clone());
        core.screen = Screen::Player;
        Some((track, 0))
    }

    fn open_library(&self, core: &mut Core, refresh: bool) -> i32 {
        core.screen = Screen::Library;
        if !self.platform.has_audio_permission() {
            core.library_note = Note::Denied;
            core.library_loaded = false;
            return EFFECT_REQUEST_PERMISSION;
        }
        if refresh || !core.library_loaded {
            self.load_library(core);
        } else if core.visible_dirty {
            Self::rebuild_visible(core);
        }
        0
    }

    /// A single short-lived worker, only on demand. Repeated taps coalesce rather than
    /// starting more workers. Query and parsing take place without the core lock.
    fn load_library(&self, core: &mut Core) {
        if core.library_loading {
            return;
        }
        core.library_loading = true;
        core.library_note = Note::Loading;
        let shared = Arc::clone(&self.core);
        let platform = Arc::clone(&self.platform);
        let worker = std::thread::Builder::new().name("bw-library".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                platform.query_tracks()
            }));
            let permission = !matches!(&result, Ok(None)) || platform.has_audio_permission();
            let mut core = shared.lock().unwrap_or_else(|e| e.into_inner());
            core.library_loading = false;
            let deleted = std::mem::take(&mut core.deleted_during_scan);
            if core.library_note == Note::Loading {
                match result {
                    Ok(Some(mut tracks)) => {
                        tracks.retain(|t| !deleted.contains(&t.uri));
                        core.library_note = if tracks.is_empty() { Note::Empty } else { Note::None };
                        let current = core.current.as_ref().map(|t| t.uri.clone());
                        if let Some(track) = core.current.as_mut() {
                            if let Some(found) = tracks.iter().find(|t| t.uri == track.uri) {
                                track.duration_ms = found.duration_ms;
                            }
                        }
                        core.playlist.set_tracks(tracks, current.as_deref());
                        core.library_loaded = true;
                        Self::rebuild_visible(&mut core);
                    }
                    Ok(None) => {
                        // Query errors are not necessarily permission denials.
                        core.library_note = if permission {
                            Note::Error(ErrorKind::Internal)
                        } else { Note::Denied };
                        core.library_loaded = false;
                        core.visible = Vec::new();
                    }
                    Err(_) => {
                        core.library_note = Note::Error(ErrorKind::Internal);
                        core.library_loaded = false;
                    }
                }
            }
            drop(core);
            platform.ui_changed();
        });
        if worker.is_err() {
            core.library_loading = false;
            core.library_loaded = false;
            core.library_note = Note::Error(ErrorKind::Internal);
        }
    }

    /// Opens the file and hands the descriptor to the engine. Called without the core lock.
    fn start(&self, track: Track, start_ms: u64) -> i32 {
        self.start_with_pause(track, start_ms, false)
    }

    fn start_with_pause(&self, mut track: Track, start_ms: u64, paused: bool) -> i32 {
        self.core().parked = false;
        if track.duration_ms == 0 { track.duration_ms = self.platform.duration_ms(&track.uri); }
        let Some(file) = self.platform.open_file(&track.uri) else {
            return self.failed_start(&track, start_ms, Note::Unavailable);
        };
        // Start gated on Android; probing is allowed but no PCM is written before focus.
        let wait_focus = !paused && self.platform.requires_focus_grant();
        {
            let mut core = self.core();
            core.note = Note::None;
            core.auto_paused = false;
            core.focus_pending = false;
        }
        self.engine.set_gain(1.0);
        if let Err(e) = self.engine.play_at_with_uri(file, start_ms, paused || wait_focus, Some(track.uri.clone())) {
            return self.failed_start(&track, start_ms, Note::Error(e.kind));
        }
        {
            let mut core = self.core();
            core.focus_pending = wait_focus && self.engine.state().0.is_active();
            if let Some(current) = core.current.as_mut() {
                if current.uri == track.uri { current.duration_ms = track.duration_ms; }
            }
            if core.current.as_ref().is_some_and(|t| t.uri == track.uri) {
                core.restore_ms = start_ms;
                self.save(&mut core, start_ms);
                core.metadata_dirty_uri = None;
            }
        }
        if !paused { self.platform.request_focus(); }
        EFFECT_START_SERVICE
    }

    fn apply_tags(core: &mut Core, uri: &str, tags: &TrackTags) -> bool {
        let mut changed = false;
        if let Some(track) = core.current.as_mut().filter(|t| t.uri == uri) {
            if let Some(title) = &tags.title {
                if track.title != *title { track.title.clone_from(title); changed = true; }
            }
            if let Some(artist) = &tags.artist {
                if track.artist != *artist { track.artist.clone_from(artist); changed = true; }
            }
            if changed { core.metadata_dirty_uri = Some(uri.to_owned()); }
        }
        // The old worker may finish parsing after Next has selected another track.
        // Keep its tags in its own queue row, never on the new current track.
        let row_changed = core.playlist.update_tags(uri, tags.title.as_deref(), tags.artist.as_deref());
        // Tags cannot change folder membership. Coalesce hidden search updates until
        // the library is opened, avoiding a full scan on each background track change.
        if row_changed && !core.query.is_empty() {
            if core.screen == Screen::Library {
                Self::rebuild_visible(core);
            } else {
                core.visible_dirty = true;
            }
        }
        changed || row_changed
    }

    fn failed_start(&self, track: &Track, at: u64, note: Note) -> i32 {
        // The UI has selected the replacement. Do not keep playing an unrelated file.
        self.engine.close_for_reconfigure();
        {
            let mut core = self.core();
            core.note = note;
            core.auto_paused = false;
            core.focus_pending = false;
            if core.current.as_ref().is_some_and(|t| t.uri == track.uri) {
                core.restore_ms = at;
                self.save(&mut core, at);
            }
        }
        self.platform.stop_service();
        self.platform.abandon_focus();
        0
    }

    fn push_session(&self, core: &Core, state: State) {
        let (title, artist) = match &core.current {
            Some(t) => (t.title.as_str(), t.artist.as_str()),
            None => ("", ""),
        };
        self.platform.show_session(
            media_session::playback_state(state),
            title,
            artist,
            media_session::actions(core.playlist.len()),
        );
    }

    /// Where to resume the current track: the saved position until something has played, 0
    /// after a track ended by itself, otherwise the live position.
    fn position(&self, core: &Core) -> u64 {
        match self.engine.state().0 {
            State::Idle | State::Ended | State::Stopped | State::Failed => core.restore_ms,
            _ => self.engine.position_ms(),
        }
    }

    /// Only real preference changes write a tiny file. No progress, background timer,
    /// track change, or ordinary navigation writes preferences.
    fn save_settings_if_changed(&self, core: &mut Core) {
        let settings = Settings {
            english: core.lang == Lang::En, red: core.red, mode: self.engine.mode(),
            shuffle: core.playlist.shuffle(), repeat: core.playlist.repeat(),
            eq: self.engine.eq().get(),
        };
        if settings == core.saved_settings { return; }
        if let Some(dir) = core.dir.as_deref() {
            if storage::save_settings(dir, settings).is_ok() { core.saved_settings = settings; }
        }
    }

    fn save(&self, core: &mut Core, position_ms: u64) {
        let (Some(dir), Some(track)) = (core.dir.as_deref(), core.current.as_ref()) else {
            return;
        };
        // Opening, focus gating and Paused can publish exactly the same position.
        // Skip the rename and fsync only after a successful write (or load).
        if core.saved_last.as_ref().is_some_and(|last|
            last.position_ms == position_ms && last.uri == track.uri
                && last.title == track.title && last.artist == track.artist) {
            return;
        }
        let last = Last {
            uri: track.uri.clone(), position_ms, title: track.title.clone(), artist: track.artist.clone(),
        };
        if storage::save(dir, &last).is_ok() { core.saved_last = Some(last); }
    }
}

/// `id<TAB>title<TAB>artist<TAB>folder<TAB>duration_ms<TAB>file_name` (older rows accepted).
pub fn parse_tracks(text: &str) -> impl Iterator<Item = Track> + '_ {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(6, '\t');
            let id = fields.next()?.trim();
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut title = fields.next().unwrap_or("").trim().to_string();
            let mut artist = fields.next().unwrap_or("").trim().to_string();
            if artist.eq_ignore_ascii_case("<unknown>") {
                artist.clear();
            }
            let folder = fields.next().unwrap_or("").trim_end_matches('/').to_owned();
            let duration_ms = fields.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let file_name = fields.next().unwrap_or("").trim().to_owned();
            if title.is_empty() || title.eq_ignore_ascii_case("<unknown>") {
                title = strip_extension(&file_name);
            }
            Some(Track {
                uri: format!("content://media/external/audio/media/{}", id),
                title,
                artist,
                folder, duration_ms, file_name,
            })
        })
}

/// One folded text key, built only during explicit searches or visible tag refreshes.
fn append_search_key(out: &mut String, text: &str) {
    for ch in text.chars().flat_map(char::to_lowercase) {
        match ch {
            'ё' => out.push('е'),
            '_' | '-' | '.' | '/' | '\\' | '—' | '–' | '(' | ')' | '[' | ']' | ',' | ':' | '|' => out.push(' '),
            c if c.is_whitespace() => out.push(' '),
            c => out.push(c),
        }
    }
}

fn search_key(text: &str) -> String {
    let mut key = String::with_capacity(text.len());
    append_search_key(&mut key, text);
    key
}

fn strip_extension(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_string(),
        _ => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_engine::{Sink, SoundMode};
    use crate::decoder::StreamInfo;
    use crate::error::Error;
    use crate::testutil::{lock_fd, open_temp, wav_bytes};
    use crate::ui::ID_PLAY_PAUSE;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// The phone side, faked: a long WAV for every track and a count of how often it was asked.
    struct FakePlatform {
        opens: AtomicUsize,
        wav: Vec<u8>,
        queries: AtomicUsize,
        query_thread: Mutex<Option<std::thread::ThreadId>>,
        query_gate: Mutex<()>,
        capture_supported: std::sync::atomic::AtomicBool,
        capture_enabled: std::sync::atomic::AtomicBool,
        refuse_open: std::sync::atomic::AtomicBool,
        focus_required: std::sync::atomic::AtomicBool,
        focus_requests: AtomicUsize,
    }

    impl Platform for FakePlatform {
        fn open_file(&self, _uri: &str) -> Option<File> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if self.refuse_open.load(Ordering::SeqCst) { return None; }
            Some(open_temp(&self.wav))
        }
        fn query_tracks(&self) -> Option<Vec<Track>> {
            self.queries.fetch_add(1, Ordering::SeqCst);
            *self.query_thread.lock().unwrap() = Some(std::thread::current().id());
            let _gate = self.query_gate.lock().unwrap();
            Some(parse_tracks("1\tOne\tA\tMusic/Rock/\t34000\tWolf.FLAC\n2\tTwo\tB\tMusic/Other/\t34000\tSecond.M4A\n").collect())
        }
        fn has_audio_permission(&self) -> bool {
            true
        }
        fn display_name(&self, _uri: &str) -> Option<String> {
            None
        }
        fn set_streamer(&self, enabled: bool) -> bool {
            if !self.capture_supported.load(Ordering::SeqCst) { return false; }
            self.capture_enabled.store(enabled, Ordering::SeqCst);
            true
        }
        fn show_session(&self, _state: i32, _title: &str, _artist: &str, _actions: i32) {}
        fn stop_service(&self) {}
        fn request_focus(&self) { self.focus_requests.fetch_add(1, Ordering::SeqCst); }
        fn requires_focus_grant(&self) -> bool { self.focus_required.load(Ordering::SeqCst) }
        fn abandon_focus(&self) {}
        fn ui_changed(&self) {}
    }

    /// An output that takes real time per write, so a track stays "playing" for a while.
    struct SlowSink {
        channels: usize,
    }

    impl Sink for SlowSink {
        fn open(&mut self, info: StreamInfo) -> Result<(), Error> {
            self.channels = info.channels as usize;
            Ok(())
        }
        fn start(&mut self) -> Result<(), Error> {
            Ok(())
        }
        fn pause(&mut self) -> Result<(), Error> {
            Ok(())
        }
        fn write(&mut self, samples: &[f64]) -> Result<usize, Error> {
            std::thread::sleep(Duration::from_millis(8));
            Ok(samples.len() / self.channels)
        }
        fn drain(&mut self, _should_abort: &dyn Fn() -> bool) -> Result<(), Error> { Ok(()) }
        fn close(&mut self) {}
    }

    fn controller(frames: u32) -> (Controller, Arc<FakePlatform>) {
        let platform = Arc::new(FakePlatform {
            opens: AtomicUsize::new(0),
            wav: wav_bytes(44_100, 1, frames),
            queries: AtomicUsize::new(0),
            query_thread: Mutex::new(None),
            query_gate: Mutex::new(()),
            capture_supported: std::sync::atomic::AtomicBool::new(true),
            capture_enabled: std::sync::atomic::AtomicBool::new(false),
            refuse_open: std::sync::atomic::AtomicBool::new(false),
            focus_required: std::sync::atomic::AtomicBool::new(false),
            focus_requests: AtomicUsize::new(0),
        });
        let engine = Engine::new(Arc::new(|_mode| -> Box<dyn Sink> { Box::new(SlowSink { channels: 1 }) }));
        let as_platform: Arc<dyn Platform> = platform.clone();
        (Controller::new(engine, as_platform), platform)
    }

    fn wait_for(c: &Controller, want: State) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while c.engine().state().0 != want {
            assert!(Instant::now() < deadline, "never reached {want:?}, now {:?}", c.engine().state());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_library(c: &Controller) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while c.item_count() != 2 {
            assert!(Instant::now() < deadline, "library did not load");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn hidden_search_is_refreshed_once_on_return_and_visible_search_is_live() {
        let (c, platform) = controller(1000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.search("renamed");
        c.click(ID_BACK);
        let uri = "content://media/external/audio/media/1";
        let tags = TrackTags { title: Some("Renamed".into()), artist: None };
        {
            let mut core = c.core();
            assert!(Controller::apply_tags(&mut core, uri, &tags));
            assert!(core.visible_dirty);
            assert!(core.visible.is_empty());
        }
        c.click(ID_MUSIC);
        assert!(!c.core().visible_dirty);
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "Renamed — A");
        let tags = TrackTags { title: Some("Original".into()), artist: None };
        assert!(Controller::apply_tags(&mut c.core(), uri, &tags));
        assert_eq!(c.item_count(), 0);
        assert_eq!(platform.queries.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn sound_validates_current_uri_but_does_not_allow_seek() {
        let (c, _) = controller(1000);
        let uri = "content://media/external/audio/media/1";
        c.core().current = Some(Track { uri: uri.into(), duration_ms: 60_000, ..Track::default() });
        assert!(!c.screen().contains("\nX|"));
        c.click(ID_SOUND);
        assert!(c.screen().contains("\nX|"));
        assert!(c.progress().ends_with(uri));
        assert_eq!(c.seek(uri, 500), 0);
        c.core().current.as_mut().unwrap().uri = "content://different".into();
        assert!(!c.progress().ends_with(uri));
        c.click(ID_EQ);
        assert!(c.progress().is_empty());
        assert!(!c.screen().contains("\nX|"));
        c.shutdown();
    }

    #[test]
    fn recovered_tags_update_current_track_and_queue_without_changing_selection() {
        let (c, p) = controller(1000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        let mut core = c.core();
        core.current = core.playlist.select(0).cloned();
        let uri = core.current.as_ref().unwrap().uri.clone();
        let tags = TrackTags { title: Some("Новое название".into()), artist: Some("Исполнитель".into()) };
        assert!(!Controller::apply_tags(&mut core, "content://different", &tags));
        assert!(Controller::apply_tags(&mut core, &uri, &tags));
        assert_eq!(core.current.as_ref().unwrap().title, "Новое название");
        assert_eq!(core.playlist.current().unwrap().artist, "Исполнитель");
        assert_eq!(core.playlist.current().unwrap().uri, uri);
        assert!(!Controller::apply_tags(&mut core, &uri, &TrackTags::default()));
        assert_eq!(core.current.as_ref().unwrap().title, "Новое название");
        assert_eq!(p.opens.load(Ordering::SeqCst), 0);
        drop(core);
        c.shutdown();
    }

    #[test]
    fn late_tags_for_previous_track_survive_rapid_next_and_previous() {
        let (c, p) = controller(1000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        let mut core = c.core();
        core.current = core.playlist.select(0).cloned();
        let old = core.current.as_ref().unwrap().uri.clone();
        core.current = core.playlist.select(1).cloned();
        let next = core.current.clone().unwrap();
        let tags = TrackTags { title: Some("Recovered title".into()), artist: Some("Recovered artist".into()) };
        assert!(Controller::apply_tags(&mut core, &old, &tags));
        assert_eq!(core.current.as_ref(), Some(&next));
        assert_eq!(core.playlist.current(), Some(&next));
        core.current = core.playlist.previous().cloned();
        assert_eq!(core.current.as_ref().unwrap().title, "Recovered title");
        assert_eq!(core.current.as_ref().unwrap().artist, "Recovered artist");
        assert_eq!(p.opens.load(Ordering::SeqCst), 0);
        drop(core);
        c.shutdown();
    }

    #[test]
    fn preferences_survive_restart_without_opening_audio_or_library() {
        let dir = std::env::temp_dir().join(format!("bw-preferences-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let _cleanup = Cleanup(dir.clone());
        let (c, p) = controller(1_000);
        c.init(dir.to_str().unwrap());
        assert!(!dir.join("settings.cfg").exists());
        c.click(ID_SOUND);
        assert!(!dir.join("settings.cfg").exists());
        c.click(ID_ITEM_BASE + 1);
        c.click(ID_EQ);
        c.click(ID_EQ_UP3);
        c.click(ID_BACK);
        c.click(ID_BACK);
        c.click(ID_LANG);
        c.click(ID_RED);
        c.click(ID_SHUFFLE);
        c.click(ID_REPEAT);
        c.click(ID_STREAMER);
        let stored = storage::load_settings(&dir).unwrap();
        assert_eq!(stored.mode, SoundMode::Professional);
        assert_eq!(stored.eq.gains[0], 3);
        assert!(stored.eq.enabled && stored.english && stored.red && stored.shuffle);
        assert_eq!(stored.repeat, crate::playlist::Repeat::All);
        assert_eq!(std::fs::metadata(dir.join("settings.cfg")).unwrap().len(), 20);
        assert!(!dir.join("settings.cfg.tmp").exists());
        assert_eq!(p.opens.load(Ordering::SeqCst), 0);
        assert_eq!(p.queries.load(Ordering::SeqCst), 0);
        c.shutdown();
        let (restored, p2) = controller(1_000);
        restored.init(dir.to_str().unwrap());
        assert!(restored.core().lang == Lang::En);
        assert!(restored.core().red);
        assert!(!restored.core().streamer);
        assert!(restored.core().playlist.shuffle());
        assert_eq!(restored.core().playlist.repeat(), stored.repeat);
        assert_eq!(restored.engine.mode(), stored.mode);
        assert_eq!(restored.engine.eq().get(), stored.eq);
        assert_eq!(restored.engine.state().0, State::Idle);
        assert_eq!(p2.opens.load(Ordering::SeqCst), 0);
        assert_eq!(p2.queries.load(Ordering::SeqCst), 0);
        restored.shutdown();
        std::fs::write(dir.join("settings.cfg"), b"broken").unwrap();
        let (fallback, _) = controller(1_000);
        fallback.init(dir.to_str().unwrap());
        assert_eq!(fallback.engine.mode(), SoundMode::Gaming);
        assert_eq!(fallback.engine.eq().get(), crate::equalizer::EqSettings::FLAT);
        assert!(!fallback.core().red);
        fallback.shutdown();
    }

    #[test]
    fn streamer_is_session_only_and_unsupported_never_claims_enabled() {
        let (c, p) = controller(1_000);
        assert!(!c.core().streamer);
        p.capture_supported.store(false, Ordering::SeqCst);
        assert_eq!(c.click(ID_STREAMER), 0);
        assert!(!c.core().streamer);
        assert!(c.core().note == Note::CaptureUnavailable);
        p.capture_supported.store(true, Ordering::SeqCst);
        assert_eq!(c.click(ID_STREAMER), 0);
        assert!(c.core().streamer);
        assert!(p.capture_enabled.load(Ordering::SeqCst));
        assert_eq!(p.opens.load(Ordering::SeqCst), 0);
        c.click(ID_STREAMER);
        assert!(!p.capture_enabled.load(Ordering::SeqCst));
        c.shutdown();
    }

    #[test]
    fn streamer_reopens_paused_track_without_resuming_it() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        c.open_external("content://test/audio");
        wait_for(&c, State::Playing);
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        let at = c.engine().position_ms();
        let before = p.opens.load(Ordering::SeqCst);
        assert_eq!(c.click(ID_STREAMER), EFFECT_START_SERVICE);
        wait_for(&c, State::Paused);
        assert_eq!(c.engine().position_ms(), at);
        assert_eq!(p.opens.load(Ordering::SeqCst), before + 1);
        assert!(p.capture_enabled.load(Ordering::SeqCst));
        c.shutdown();
    }

    #[test]
    fn startup_permission_grant_is_lazy_and_never_opens_audio() {
        let (c, p) = controller(1_000);
        c.permission_result(true);
        assert!(!c.core().library_loading);
        assert!(!c.core().library_loaded);
        assert_eq!(p.queries.load(Ordering::SeqCst), 0);
        assert_eq!(p.opens.load(Ordering::SeqCst), 0);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        assert_eq!(p.queries.load(Ordering::SeqCst), 1);
        assert_eq!(p.opens.load(Ordering::SeqCst), 0);
        c.click(ID_BACK);
        c.permission_result(false);
        assert!(!c.core().library_loaded);
        assert!(c.core().library_note == Note::Denied);
        assert_eq!(p.queries.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn permission_granted_in_library_starts_only_one_query() {
        let (c, p) = controller(1_000);
        let gate = p.query_gate.lock().unwrap();
        c.core().screen = Screen::Library;
        c.permission_result(true);
        c.permission_result(true);
        assert!(c.core().library_loading);
        drop(gate);
        wait_for_library(&c);
        assert_eq!(p.queries.load(Ordering::SeqCst), 1);
        assert_eq!(p.opens.load(Ordering::SeqCst), 0);
        c.shutdown();
    }

    #[test]
    fn document_picker_effect_does_not_interrupt_playback_or_rescan() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        assert_eq!(c.click(ID_OPEN_FILE), 0, "only in Music");
        assert_eq!(c.open_external("content://test/first"), EFFECT_START_SERVICE);
        wait_for(&c, State::Playing);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        let opens = p.opens.load(Ordering::SeqCst);
        let queries = p.queries.load(Ordering::SeqCst);
        assert_eq!(c.click(ID_OPEN_FILE), EFFECT_OPEN_FILE);
        assert!(c.core().screen == Screen::Library);
        assert_eq!(c.core().current.as_ref().unwrap().uri, "content://test/first");
        assert_eq!(c.engine().state().0, State::Playing);
        assert_eq!(p.opens.load(Ordering::SeqCst), opens);
        assert_eq!(p.queries.load(Ordering::SeqCst), queries);
        // A selected document uses the existing external URI playback entry point.
        assert_eq!(c.open_external("content://test/chosen"), EFFECT_START_SERVICE);
        assert!(c.core().screen == Screen::Player);
        assert_eq!(c.core().current.as_ref().unwrap().uri, "content://test/chosen");
        assert_eq!(p.opens.load(Ordering::SeqCst), opens + 1);
        c.shutdown();
    }

    #[test]
    fn library_batches_preserve_order_complete_rows_and_duplicate_names() {
        let rows = [
            "1\tВолк\t<unknown>\tMusic/Rock/\t65000\n",
            "2\tВолк\tDzek\tMusic/Other/\t70000\n3\tSong\tArtist\n",
        ];
        let batched: Vec<_> = rows.iter().flat_map(|s| parse_tracks(s)).collect();
        assert_eq!(batched, parse_tracks(&rows.concat()).collect::<Vec<_>>());
        assert_eq!(batched.len(), 3);
        assert_eq!(batched[1].folder, "Music/Other");
        assert_eq!(batched[0].artist, "");
    }

    #[test]
    fn flac_search_matches_original_filename_even_when_tags_differ() {
        let (c, platform) = controller(1000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.search("flac");
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "One — A");
        c.search("wolf.flac");
        assert_eq!(c.item_count(), 1);
        assert_eq!(platform.queries.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn m4a_and_unicode_search_match_words_across_fields_and_folder() {
        let (c, platform) = controller(1000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_FOLDERS);
        c.search("second.m4a");
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "Two — B");
        c.search("other m4a b");
        assert_eq!(c.item_count(), 1);
        c.search("m4a flac");
        assert_eq!(c.item_count(), 0);
        {
            let mut core = c.core();
            Controller::apply_tags(&mut core, "content://media/external/audio/media/2",
                &TrackTags { title: Some("Тёмный волк".into()), artist: Some("Дзек".into()) });
        }
        c.search("ДЗЕК   темный-волк");
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "Тёмный волк — Дзек");
        c.click(ID_CLEAR_SEARCH);
        assert_eq!(c.item_count(), 2);
        assert!(c.item(0).starts_with("[+]"));
        assert_eq!(platform.queries.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn search_keeps_latest_query_during_an_in_flight_library_scan() {
        let (c, p) = controller(1000);
        let gate = p.query_gate.lock().unwrap();
        c.click(ID_MUSIC);
        c.search("FLAC");
        c.search("M4A");
        assert_eq!(c.item_count(), 0);
        drop(gate);
        let end = Instant::now() + Duration::from_secs(5);
        while c.core().library_loading {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "Two — B");
        assert_eq!(p.queries.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn missing_title_keeps_real_filename_visible() {
        let tracks: Vec<_> = parse_tracks("1\t<unknown>\t<UNKNOWN>\tMusic/Wolf/\t9000\tMy Song.M4A\n").collect();
        assert_eq!(tracks[0].title, "My Song");
        assert_eq!(tracks[0].artist, "");
        assert_eq!(tracks[0].file_name, "My Song.M4A");
    }

    #[test]
    fn deleting_current_track_closes_audio_and_clears_resume_state() {
        let _g = lock_fd();
        let (c, _) = controller(1_500_000);
        let dir = std::env::temp_dir().join(format!("bw-delete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        c.init(dir.to_str().unwrap());
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_ITEM_BASE);
        wait_for(&c, State::Playing);
        let uri = c.core().current.as_ref().unwrap().uri.clone();
        assert!(storage::load(&dir).is_some());
        c.click(ID_SOUND);
        assert!(c.screen().contains(&uri));
        c.track_deleted(&uri, "");
        assert_eq!(c.engine.state().0, State::Idle);
        assert!(c.core().current.is_none());
        assert_eq!(c.core().playlist.len(), 1);
        assert!(storage::load(&dir).is_none());
        assert_eq!(c.command(CMD_TILE_STATE), TILE_NO_TRACK);
        assert!(!c.screen().contains(&uri));
        assert!(c.progress().is_empty());
        c.shutdown();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deletion_of_old_track_does_not_stop_new_track_and_filters_inflight_scan() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_ITEM_BASE + 1);
        wait_for(&c, State::Playing);
        let current = c.core().current.as_ref().unwrap().uri.clone();
        let old = "content://media/external/audio/media/1";
        let gate = p.query_gate.lock().unwrap();
        c.click(ID_MUSIC);
        c.click(ID_REFRESH);
        c.track_deleted("content://document/flac", old);
        drop(gate);
        let end = Instant::now() + Duration::from_secs(5);
        while c.core().library_loading {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "Two — B");
        assert_eq!(c.core().current.as_ref().unwrap().uri, current);
        assert_eq!(c.engine.state().0, State::Playing);
        c.shutdown();
    }

    #[test]
    fn library_queries_on_a_worker() {
        let (c, platform) = controller(1_000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        assert_eq!(platform.queries.load(Ordering::SeqCst), 1);
        assert_ne!(*platform.query_thread.lock().unwrap(), Some(std::thread::current().id()));
        assert_eq!(c.item(0), "One — A");
        c.shutdown();
    }

    #[test]
    fn folder_and_title_filters_map_back_to_original_queue_without_rescan() {
        let _g = lock_fd();
        let (c, platform) = controller(1_500_000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_FOLDERS);
        assert_eq!(c.item_count(), 2);
        assert!(c.item(0).contains("Music/Other"));
        c.click(ID_ITEM_BASE);
        assert_eq!(c.item(0), "Two — B");
        c.search("two b"); // title and artist, even in another folder
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "Two — B");
        c.search("ONE");
        assert_eq!(c.item_count(), 1);
        assert_eq!(c.item(0), "One — A");
        c.click(ID_ITEM_BASE);
        assert_eq!(c.core().current.as_ref().unwrap().uri, "content://media/external/audio/media/1");
        c.click(ID_MUSIC);
        assert_eq!(platform.queries.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn seek_checks_identity_and_keeps_paused_playback_paused() {
        let _g = lock_fd();
        let (c, platform) = controller(1_500_000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_ITEM_BASE);
        wait_for(&c, State::Playing);
        let uri = "content://media/external/audio/media/1";
        assert!(c.progress().ends_with(uri));
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        let before = platform.opens.load(Ordering::SeqCst);
        assert_eq!(c.seek("content://wrong", 500), 0);
        assert_eq!(c.seek(uri, -1), 0);
        assert_eq!(platform.opens.load(Ordering::SeqCst), before);
        assert_eq!(c.seek(uri, 500), EFFECT_START_SERVICE);
        wait_for(&c, State::Paused);
        assert_eq!(c.engine().position_ms(), 17_000);
        assert_eq!(platform.opens.load(Ordering::SeqCst), before + 1);
        assert!(c.progress().starts_with("500|1|0|00:17|00:34|"));
        c.command(CMD_PLAY);
        wait_for(&c, State::Playing);
        c.shutdown();
    }

    #[test]
    fn seek_of_inactive_track_changes_resume_position_without_opening_audio() {
        let (c, platform) = controller(1_000);
        c.core().current = Some(Track {
            uri: "content://test/last".into(), duration_ms: 60_000, ..Track::default()
        });
        assert_eq!(c.seek("content://test/last", 250), 0);
        assert_eq!(c.core().restore_ms, 15_000);
        assert_eq!(platform.opens.load(Ordering::SeqCst), 0);
        assert!(c.progress().starts_with("250|1|0|00:15|01:00|"));
        c.core().current.as_mut().unwrap().duration_ms = 0;
        assert_eq!(c.seek("content://test/last", 500), 0);
        assert_eq!(c.core().restore_ms, 15_000);
        c.shutdown();
    }

    #[test]
    fn library_refresh_coalesces_and_does_not_reopen_screen_after_back() {
        let (c, platform) = controller(1_000);
        let gate = platform.query_gate.lock().unwrap();
        c.click(ID_MUSIC);
        assert_eq!(c.item_count(), 0);
        c.click(ID_REFRESH);
        c.click(ID_REFRESH);
        c.click(ID_BACK);
        assert!(c.screen().contains("K|player"));
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(5);
        while c.core().library_loading {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(platform.queries.load(Ordering::SeqCst), 1);
        assert!(c.screen().contains("K|player"));
        c.shutdown();
    }

    #[test]
    fn missing_replacement_does_not_leave_old_audio_running() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        c.open_external("content://old");
        wait_for(&c, State::Playing);
        p.refuse_open.store(true, Ordering::SeqCst);
        assert_eq!(c.open_external("content://missing"), 0);
        assert_eq!(c.engine.state().0, State::Idle);
        assert_eq!(c.core().current.as_ref().unwrap().uri, "content://missing");
        assert!(c.core().note == Note::Unavailable);
        c.shutdown();
    }

    #[test]
    fn stale_end_event_and_advance_cannot_skip_the_current_track() {
        let _g = lock_fd();
        let (c, _) = controller(1_500_000);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_ITEM_BASE);
        wait_for(&c, State::Playing);
        let uri = c.core().current.as_ref().unwrap().uri.clone();
        assert!(c.on_engine_event(State::Ended, None).is_none());
        c.advance();
        assert_eq!(c.core().current.as_ref().unwrap().uri, uri);
        assert_eq!(c.engine.state().0, State::Playing);
        c.shutdown();
    }

    #[test]
    fn stop_after_eof_cancels_an_already_scheduled_advance() {
        let _g = lock_fd();
        let (c, p) = controller(500);
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_ITEM_BASE);
        wait_for(&c, State::Ended);
        assert!(matches!(c.on_engine_event(State::Ended, None), Some(Followup::Advance)));
        c.command(CMD_STOP);
        c.advance();
        assert_eq!(p.opens.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn saved_position_cache_skips_duplicates_and_retries_failed_writes() {
        let _g = lock_fd();
        let (c, _) = controller(1_000);
        let dir = std::env::temp_dir().join(format!("bw-write-{}", std::process::id()));
        let mut core = c.core();
        core.dir = Some(dir.clone());
        core.current = Some(Track { uri: "content://local".into(), ..Track::default() });
        c.save(&mut core, 73);
        assert!(core.saved_last.is_none());
        std::fs::create_dir_all(&dir).unwrap();
        c.save(&mut core, 73);
        assert_eq!(storage::load(&dir).unwrap().position_ms, 73);
        let before = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        // Hold the original file open so its inode cannot be reused by a rename.
        use std::os::unix::fs::MetadataExt;
        let snapshot = File::open(&before).unwrap();
        c.save(&mut core, 73);
        assert_eq!(snapshot.metadata().unwrap().ino(), std::fs::metadata(&before).unwrap().ino());
        core.current.as_mut().unwrap().title = "Updated".into();
        c.save(&mut core, 73);
        assert_eq!(storage::load(&dir).unwrap().title, "Updated");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn teardown_clears_pending_focus_and_preserves_the_position() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        c.open_external("content://test/audio");
        wait_for(&c, State::Playing);
        let deadline = Instant::now() + Duration::from_secs(3);
        while c.engine.position_ms() == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        let pos = c.engine.position_ms();
        assert!(pos > 0);
        p.focus_required.store(true, Ordering::SeqCst);
        c.command(CMD_PLAY);
        c.shutdown();
        assert_eq!(c.core().restore_ms, pos);
        assert!(!c.core().focus_pending);
        c.on_focus(FOCUS_GRANTED);
        assert_eq!(c.engine.state().0, State::Idle);
        assert_eq!(c.command(CMD_PLAY), EFFECT_START_SERVICE);
        wait_for(&c, State::Paused);
        assert_eq!(c.engine.position_ms(), pos);
        c.shutdown();
    }

    #[test]
    fn background_pause_releases_output_and_restores_on_explicit_play() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        c.open_external("content://test/bg");
        wait_for(&c, State::Playing);
        c.command(CMD_RELEASE_PAUSED);
        assert_eq!(c.engine.state().0, State::Playing);
        c.on_focus(FOCUS_LOSS_TRANSIENT);
        wait_for(&c, State::Paused);
        c.command(CMD_RELEASE_PAUSED);
        assert_eq!(c.engine.state().0, State::Paused, "transient loss must keep its session");
        c.on_focus(FOCUS_GAIN);
        wait_for(&c, State::Playing);
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        let pos = c.engine.position_ms();
        c.command(CMD_RELEASE_PAUSED);
        assert_eq!(c.engine.state().0, State::Idle);
        assert_eq!(c.command(CMD_TILE_STATE), TILE_PAUSED);
        assert!(c.service_ready());
        assert_eq!(c.core().restore_ms, pos);
        c.command(CMD_PLAY);
        wait_for(&c, State::Playing);
        assert_eq!(p.opens.load(Ordering::SeqCst), 2);
        assert!(c.engine.position_ms() >= pos);
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        c.command(CMD_RELEASE_PAUSED);
        c.command(CMD_STOP);
        assert!(!c.service_ready());
        assert_eq!(c.command(CMD_TILE_STATE), TILE_READY);
        c.shutdown();
    }

    #[test]
    fn initial_and_resumed_playback_wait_for_focus_grant() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        p.focus_required.store(true, Ordering::SeqCst);
        assert_eq!(c.open_external("content://test/audio"), EFFECT_START_SERVICE);
        wait_for(&c, State::Paused);
        assert!(c.core().focus_pending);
        c.command(CMD_RELEASE_PAUSED);
        assert_eq!(c.engine.state().0, State::Paused);
        assert!(c.service_ready());
        assert!(p.focus_requests.load(Ordering::SeqCst) >= 1);
        c.on_focus(FOCUS_GRANTED);
        wait_for(&c, State::Playing);
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        let before = p.focus_requests.load(Ordering::SeqCst);
        assert!(c.service_ready());
        assert_eq!(p.focus_requests.load(Ordering::SeqCst), before);
        c.command(CMD_PLAY);
        assert!(c.core().focus_pending);
        assert!(c.engine.pause_requested());
        c.command(CMD_PLAY);
        assert!(c.core().focus_pending, "repeated Play must not cancel pending focus");
        c.on_focus(FOCUS_DENIED);
        assert!(!c.core().focus_pending);
        c.on_focus(FOCUS_GAIN);
        assert!(c.engine.pause_requested());
        c.command(CMD_PLAY);
        c.command(CMD_PAUSE);
        c.on_focus(FOCUS_GRANTED);
        assert!(c.engine.pause_requested(), "late grant must not undo a manual pause");
        c.shutdown();
    }

    #[test]
    fn transient_focus_loss_during_opening_pauses_before_pcm() {
        let _g = lock_fd();
        let (mut c, _) = controller(100_000);
        let gate = Arc::new(Mutex::new(()));
        let worker_gate = Arc::clone(&gate);
        let hold = gate.lock().unwrap();
        c.engine = Engine::new(Arc::new(move |_| -> Box<dyn Sink> {
            let _guard = worker_gate.lock().unwrap();
            Box::new(SlowSink { channels: 1 })
        }));
        c.open_external("content://test/opening");
        assert_eq!(c.engine.state().0, State::Opening);
        c.on_focus(FOCUS_LOSS_TRANSIENT);
        assert!(c.engine.pause_requested());
        assert!(c.core().auto_paused);
        drop(hold);
        wait_for(&c, State::Paused);
        c.on_focus(FOCUS_GAIN);
        wait_for(&c, State::Playing);
        c.shutdown();
    }

    #[test]
    fn explicit_pause_during_focus_loss_does_not_auto_resume() {
        let _g = lock_fd();
        let (c, _) = controller(1_500_000);
        assert_eq!(c.open_external("content://test/audio"), EFFECT_START_SERVICE);
        wait_for(&c, State::Playing);
        c.on_focus(FOCUS_LOSS_TRANSIENT);
        wait_for(&c, State::Paused);
        c.command(CMD_PAUSE);
        c.on_focus(FOCUS_GAIN);
        assert!(!c.core().auto_paused);
        assert_eq!(c.engine().state().0, State::Paused);
        c.shutdown();
    }

    #[test]
    fn the_sound_list_marks_the_chosen_mode_and_choosing_changes_it() {
        let (c, _) = controller(1_000);
        c.click(ID_SOUND);
        let screen = c.screen();
        assert!(screen.contains("K|library"));
        assert_eq!(c.item_count(), MODES);
        assert!(c.item(0).starts_with("> "), "{}", c.item(0));
        assert!(c.item(1).starts_with("  "), "{}", c.item(1));
        c.click(ID_ITEM_BASE + 1);
        assert_eq!(c.engine().mode(), SoundMode::Professional);
        assert!(c.item(1).starts_with("> "));
        assert!(c.item(0).starts_with("  "));
        c.click(ID_ITEM_BASE);
        assert_eq!(c.engine().mode(), SoundMode::Gaming);
        c.shutdown();
    }

    #[test]
    fn switching_to_gaming_closes_old_professional_even_if_file_is_unavailable() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        c.engine().set_mode(SoundMode::Professional);
        c.open_external("content://test/audio");
        wait_for(&c, State::Playing);
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        let at = c.engine().position_ms();
        p.refuse_open.store(true, Ordering::SeqCst);
        c.click(ID_SOUND);
        assert_eq!(c.click(ID_ITEM_BASE), 0);
        assert_eq!(c.engine().mode(), SoundMode::Gaming);
        assert_eq!(c.engine().state().0, State::Idle);
        assert_eq!(c.core().restore_ms, at);
        assert!(c.core().note == Note::Unavailable);
        c.shutdown();
    }

    #[test]
    fn mode_change_restarts_paused_playback_without_resuming() {
        let _g = lock_fd();
        let (c, p) = controller(1_500_000);
        c.engine().set_mode(SoundMode::Professional);
        c.open_external("content://test/audio");
        wait_for(&c, State::Playing);
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        let at = c.engine().position_ms();
        c.click(ID_SOUND);
        assert_eq!(c.click(ID_ITEM_BASE), EFFECT_START_SERVICE);
        wait_for(&c, State::Paused);
        assert_eq!(c.engine().mode(), SoundMode::Gaming);
        assert_eq!(c.engine().position_ms(), at);
        assert_eq!(p.opens.load(Ordering::SeqCst), 2);
        c.shutdown();
    }

    #[test]
    fn mode_change_during_opening_preserves_pending_pause() {
        let _g = lock_fd();
        let (mut c, p) = controller(100_000);
        let gate = Arc::new(Mutex::new(()));
        let worker_gate = Arc::clone(&gate);
        let hold = gate.lock().unwrap();
        c.engine = Engine::new(Arc::new(move |_mode| -> Box<dyn Sink> {
            let _guard = worker_gate.lock().unwrap();
            Box::new(SlowSink { channels: 1 })
        }));
        c.engine().set_mode(SoundMode::Professional);
        c.open_external("content://test/audio");
        assert_eq!(c.engine().state().0, State::Opening);
        c.command(CMD_PAUSE);
        let outcome = c.choose_mode(&mut c.core(), 0);
        assert!(outcome.reconfigure);
        assert!(outcome.pause_after);
        assert!(outcome.start.is_some());
        drop(hold);
        c.engine.close_for_reconfigure();
        let (track, at) = outcome.start.unwrap();
        assert_eq!(c.start_with_pause(track, at, outcome.pause_after), EFFECT_START_SERVICE);
        wait_for(&c, State::Paused);
        assert_eq!(c.engine().mode(), SoundMode::Gaming);
        assert_eq!(p.opens.load(Ordering::SeqCst), 2);
        c.shutdown();
    }

    #[test]
    fn quick_settings_state_does_not_start_or_scan_and_play_resumes_saved_track() {
        let _g = lock_fd();
        let (c, platform) = controller(1_500_000);
        assert_eq!(c.command(CMD_TILE_STATE), TILE_NO_TRACK);
        assert_eq!(c.command(CMD_PLAY), 0);
        assert_eq!(platform.opens.load(Ordering::SeqCst), 0);
        let dir = std::env::temp_dir().join(format!("bw-tile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let _cleanup = Cleanup(dir.clone());
        storage::save(&dir, &Last {
            uri: "content://media/external/audio/media/1".into(),
            title: "One".into(), artist: "A".into(), position_ms: 250,
        }).unwrap();
        c.init(dir.to_str().unwrap());
        assert_eq!(c.command(CMD_TILE_STATE), TILE_READY);
        assert_eq!(platform.opens.load(Ordering::SeqCst), 0);
        assert_eq!(c.command(CMD_PLAY), EFFECT_START_SERVICE);
        wait_for(&c, State::Playing);
        assert_eq!(c.command(CMD_TILE_STATE), TILE_PLAYING);
        assert!(c.engine().position_ms() >= 250);
        c.command(CMD_PAUSE);
        wait_for(&c, State::Paused);
        assert_eq!(c.command(CMD_TILE_STATE), TILE_PAUSED);
        c.command(CMD_PLAY);
        wait_for(&c, State::Playing);
        assert_eq!(platform.opens.load(Ordering::SeqCst), 1);
        c.shutdown();
    }

    #[test]
    fn presets_are_selectable_and_manual_edits_are_reported_as_custom() {
        let (c, _) = controller(1_000);
        c.click(ID_LANG); // This test asserts the English labels.
        c.click(ID_SOUND);
        c.click(ID_EQ);
        c.click(ID_EQ_PRESETS);
        assert_eq!(c.item_count(), EQ_PRESETS);
        assert_eq!(c.item(0), "> Flat");
        assert!(c.item(3).starts_with("  "), "{}", c.item(3));

        c.click(ID_ITEM_BASE + EqPreset::Rock as i32);
        let settings = c.engine().eq().get();
        assert!(settings.enabled);
        assert_eq!(settings.gains, EqPreset::Rock.gains());
        assert_eq!(c.item_count(), BANDS, "selecting a profile returns to the band editor");
        assert!(c.screen().contains("Preset: Rock"));

        c.click(ID_EQ_UP1);
        assert!(c.screen().contains("Preset: Custom"));

        for (preset, name) in [(EqPreset::LoFi, "Lo-Fi"), (EqPreset::Punk, "Punk"), (EqPreset::DeepWave, "Deep / Wave"), (EqPreset::NightDrive, "Night Drive 2.0")] {
            c.click(ID_EQ_PRESETS);
            c.click(ID_ITEM_BASE + preset as i32);
            assert_eq!(c.engine().eq().get().gains, preset.gains());
            assert!(c.screen().contains(&format!("Preset: {name}")));
        }

        c.click(ID_EQ_PRESETS);
        c.click(ID_ITEM_BASE + EqPreset::Flat as i32);
        assert_eq!(c.engine().eq().get(), crate::equalizer::EqSettings::FLAT);
        assert!(c.screen().contains("Preset: Flat"));
        c.shutdown();
    }

    #[test]
    fn the_equalizer_buttons_act_on_the_chosen_band() {
        let (c, _) = controller(1_000);
        c.click(ID_SOUND);
        c.click(ID_EQ);
        assert_eq!(c.item_count(), BANDS);
        assert!(c.screen().contains("ВЫКЛ"));
        c.click(ID_ITEM_BASE + 5); // 1 kHz
        assert!(c.item(5).starts_with('>'));
        assert!(c.item(4).starts_with(' '));
        c.click(ID_EQ_UP3);
        let eq = c.engine().eq().get();
        assert_eq!(eq.gains[5], 3);
        assert!(eq.enabled, "touching a band switches the equalizer on");
        assert!(c.screen().contains("ВКЛ"));
        c.click(ID_EQ_DOWN1);
        assert_eq!(c.engine().eq().get().gains[5], 2);
        for _ in 0..10 {
            c.click(ID_EQ_UP3);
        }
        assert_eq!(c.engine().eq().get().gains[5], 12);
        assert!(c.item(5).contains("+12"), "{}", c.item(5));
        assert_eq!(c.engine().eq().get().gains[4], 0, "other bands untouched");
        c.click(ID_EQ_RESET);
        assert_eq!(c.engine().eq().get().gains, [0; BANDS]);
        assert!(c.engine().eq().get().enabled);
        c.click(ID_EQ_TOGGLE);
        assert!(!c.engine().eq().get().enabled);
        assert!(c.screen().contains("ВЫКЛ"));
        c.shutdown();
    }

    #[test]
    fn back_walks_up_one_level_at_a_time() {
        let (c, _) = controller(1_000);
        c.click(ID_SOUND);
        c.click(ID_EQ);
        assert!(c.screen().contains("K|library"));
        c.click(ID_EQ_PRESETS);
        assert!(c.screen().contains("ПРЕСЕТЫ ЭКВАЛАЙЗЕРА"));
        c.click(ID_BACK);
        assert!(c.screen().contains("LIST|10"), "back from presets lands on Equalizer");
        c.click(ID_BACK);
        assert!(c.screen().contains("LIST|2"), "back from the equalizer lands on Sound");
        c.click(ID_BACK);
        assert!(c.screen().contains("K|player"));
        c.shutdown();
    }

    #[test]
    fn switching_the_mode_restarts_a_playing_track_and_keeps_a_paused_one_paused() {
        let _g = lock_fd();
        let (c, platform) = controller(1_500_000); // about three seconds with SlowSink
        c.click(ID_MUSIC);
        wait_for_library(&c);
        c.click(ID_ITEM_BASE); // the first track
        assert_eq!(platform.opens.load(Ordering::SeqCst), 1);
        wait_for(&c, State::Playing);

        c.click(ID_SOUND);
        c.click(ID_ITEM_BASE + 1); // Professional while playing
        assert_eq!(c.engine().mode(), SoundMode::Professional);
        assert_eq!(platform.opens.load(Ordering::SeqCst), 2, "the track was reopened");
        wait_for(&c, State::Playing);

        c.click(ID_ITEM_BASE + 1); // the mode it already has: nothing happens
        assert_eq!(platform.opens.load(Ordering::SeqCst), 2);

        c.click(ID_BACK);
        c.click(ID_PLAY_PAUSE);
        wait_for(&c, State::Paused);
        c.click(ID_SOUND);
        c.click(ID_ITEM_BASE); // Gaming while paused
        assert_eq!(c.engine().mode(), SoundMode::Gaming);
        assert_eq!(platform.opens.load(Ordering::SeqCst), 3);
        wait_for(&c, State::Paused);
        c.shutdown();
    }

    #[test]
    fn switching_the_mode_with_nothing_playing_only_stores_it() {
        let (c, platform) = controller(1_000);
        c.click(ID_SOUND);
        c.click(ID_ITEM_BASE + 1);
        assert_eq!(c.engine().mode(), SoundMode::Professional);
        assert_eq!(platform.opens.load(Ordering::SeqCst), 0);
        c.shutdown();
    }
}
