//! The play queue: the tracks of the list shown last, the current one, shuffle and repeat.
//! Track list and shuffle order remain in RAM; only shuffle/repeat preferences are saved.

use std::time::{SystemTime, UNIX_EPOCH};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    /// Content URI the platform can open (MediaStore item or a URI handed over by Android).
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub folder: String,
    /// Original MediaStore display filename, independent of embedded tags.
    pub file_name: String,
    pub duration_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeat {
    Off,
    All,
    One,
}

pub struct Playlist {
    tracks: Vec<Track>,
    /// Only recovered tags for files in the current library, never persisted.
    recovered: BTreeMap<String, (Option<String>, Option<String>)>,
    /// Allocated only for shuffled playback. Sequential playback indexes tracks directly.
    order: Vec<usize>,
    /// Position inside `order` of the current track.
    pos: Option<usize>,
    shuffle: bool,
    repeat: Repeat,
    rng: u64,
}

impl Default for Playlist {
    fn default() -> Self {
        Self::new()
    }
}

impl Playlist {
    pub fn new() -> Playlist {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Playlist {
            tracks: Vec::new(),
            recovered: BTreeMap::new(),
            order: Vec::new(),
            pos: None,
            shuffle: false,
            repeat: Repeat::Off,
            rng: nanos | 1,
        }
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn track(&self, index: usize) -> Option<&Track> {
        self.tracks.get(index)
    }

    /// Correct metadata for a known URI without rebuilding shuffle order or selecting a row.
    pub fn update_tags(&mut self, uri: &str, title: Option<&str>, artist: Option<&str>) -> bool {
        if title.is_none() && artist.is_none() { return false; }
        // Usually the selected track. A late decoder callback may refer to an older row.
        let index = self.current_index()
            .filter(|&i| self.tracks.get(i).is_some_and(|track| track.uri == uri))
            .or_else(|| self.tracks.iter().position(|track| track.uri == uri));
        let Some(index) = index else { return false; };
        let track = &mut self.tracks[index];
        let cached = self.recovered.entry(uri.to_owned()).or_default();
        if let Some(title) = title { cached.0 = Some(title.to_owned()); }
        if let Some(artist) = artist { cached.1 = Some(artist.to_owned()); }
        let mut changed = false;
        if let Some(title) = title {
            if track.title != title { track.title = title.to_owned(); changed = true; }
        }
        if let Some(artist) = artist {
            if track.artist != artist { track.artist = artist.to_owned(); changed = true; }
        }
        changed
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    pub fn current(&self) -> Option<&Track> {
        self.tracks.get(self.current_index()?)
    }

    fn current_index(&self) -> Option<usize> {
        let p = self.pos?;
        if self.shuffle {
            self.order.get(p).copied()
        } else {
            Some(p)
        }
    }

    /// Replaces the tracks. `current_uri` stays current if it is still in the new list.
    pub fn set_tracks(&mut self, mut tracks: Vec<Track>, current_uri: Option<&str>) {
        // MediaStore may return numeric filenames again on refresh. Carry recovered
        // fields only for URIs still present; removed files release their cache entries.
        let mut old = std::mem::take(&mut self.recovered);
        for track in &mut tracks {
            if let Some(tags) = old.remove(&track.uri) {
                if let Some(title) = &tags.0 { track.title.clone_from(title); }
                if let Some(artist) = &tags.1 { track.artist.clone_from(artist); }
                self.recovered.insert(track.uri.clone(), tags);
            }
        }
        self.tracks = tracks;
        let current = current_uri.and_then(|u| self.tracks.iter().position(|t| t.uri == u));
        self.rebuild_order(current);
    }

    /// Remove the exact confirmed URI and optional MediaStore alias. Rebuild the index
    /// without selecting a different track or retaining recovered tags for the removed row.
    pub fn remove_uris(&mut self, uri: &str, alias: &str) {
        if !self.tracks.iter().any(|t| t.uri == uri || t.uri == alias) { return; }
        let current = self.current().map(|t| t.uri.clone());
        let old = std::mem::take(&mut self.tracks);
        let tracks = old.into_iter().filter(|t| t.uri != uri && t.uri != alias).collect();
        self.set_tracks(tracks, current.as_deref());
    }

    /// Makes the track at `index` (index in the list) the current one.
    pub fn select(&mut self, index: usize) -> Option<&Track> {
        if index >= self.tracks.len() {
            return None;
        }
        self.pos = if self.shuffle {
            self.order.iter().position(|&i| i == index)
        } else {
            Some(index)
        };
        self.current()
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle == on {
            return;
        }
        let current = self.current_index();
        self.shuffle = on;
        self.rebuild_order(current);
    }

    pub fn set_repeat(&mut self, repeat: Repeat) { self.repeat = repeat; }

    pub fn cycle_repeat(&mut self) {
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
    }

    /// True if a track that ended by itself is followed by another one.
    pub fn can_advance_after_end(&self) -> bool {
        let n = self.tracks.len();
        match self.pos {
            None => false,
            Some(p) => self.repeat != Repeat::Off || p + 1 < n,
        }
    }

    /// The track after the current one. `auto` is true when the last track ended by itself
    /// (repeat-one then repeats it); a manual Next never repeats the same track.
    pub fn advance(&mut self, auto: bool) -> Option<&Track> {
        let n = self.tracks.len();
        if n == 0 {
            return None;
        }
        let Some(p) = self.pos else {
            self.pos = Some(0);
            return self.current();
        };
        if auto && self.repeat == Repeat::One {
            return self.current();
        }
        if p + 1 < n {
            self.pos = Some(p + 1);
        } else if self.repeat == Repeat::All {
            if self.shuffle {
                // A new random round that does not start with the track just played.
                let last = self.order[p];
                self.rebuild_order(Some(last));
                self.pos = Some(if n > 1 { 1 } else { 0 });
            } else {
                self.pos = Some(0);
            }
        } else {
            return None;
        }
        self.current()
    }

    /// The track before the current one; at the start it wraps (repeat all) or restarts.
    pub fn previous(&mut self) -> Option<&Track> {
        let n = self.tracks.len();
        if n == 0 {
            return None;
        }
        let Some(p) = self.pos else {
            self.pos = Some(0);
            return self.current();
        };
        if p > 0 {
            self.pos = Some(p - 1);
        } else if self.repeat == Repeat::All {
            self.pos = Some(n - 1);
        }
        self.current()
    }

    fn rebuild_order(&mut self, current: Option<usize>) {
        let n = self.tracks.len();
        if !self.shuffle {
            // Drop the allocation too: a sequential queue needs no second array.
            self.order = Vec::new();
            self.pos = current.filter(|&i| i < n);
            return;
        }
        self.order.clear();
        self.order.extend(0..n);
        if n > 1 {
            for i in (1..n).rev() {
                let j = (self.next_random() % (i as u64 + 1)) as usize;
                self.order.swap(i, j);
            }
            // The current track goes first, so "next" never repeats it at once.
            if let Some(c) = current {
                if let Some(p) = self.order.iter().position(|&i| i == c) {
                    self.order.swap(0, p);
                }
            }
        }
        self.pos = current.and_then(|c| self.order.iter().position(|&i| i == c));
    }

    /// xorshift64: a few lines instead of a random-number dependency.
    fn next_random(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> Playlist {
        let mut p = Playlist::new();
        p.set_tracks((0..4).map(|i| Track {
            uri: i.to_string(), title: i.to_string(), ..Track::default()
        }).collect(), Some("0"));
        p
    }

    #[test]
    fn sequential_queue_needs_no_index_allocation_and_keeps_current_on_shuffle_toggle() {
        let mut p = queue();
        assert_eq!(p.order.capacity(), 0);
        assert_eq!(p.select(2).unwrap().uri, "2");
        assert_eq!(p.previous().unwrap().uri, "1");
        p.set_shuffle(true);
        assert_eq!(p.order.len(), 4);
        assert_eq!(p.current().unwrap().uri, "1");
        let next = p.advance(false).unwrap().uri.clone();
        p.set_shuffle(false);
        assert_eq!(p.order.capacity(), 0);
        assert_eq!(p.current().unwrap().uri, next);
        assert!(p.select(99).is_none());
        assert_eq!(p.current().unwrap().uri, next);
    }

    #[test]
    fn refresh_preserves_recovered_fields_and_drops_removed_files() {
        let mut p = queue();
        assert!(p.update_tags("0", Some("Title zero"), None));
        assert!(p.update_tags("1", None, Some("Artist one")));
        p.set_tracks(vec![Track { uri: "0".into(), title: "numeric".into(),
            artist: "Android artist".into(), ..Track::default() }], Some("0"));
        assert_eq!(p.current().unwrap().title, "Title zero");
        assert_eq!(p.current().unwrap().artist, "Android artist");
        assert_eq!(p.recovered.len(), 1);
        assert!(!p.recovered.contains_key("1"));
        p.set_tracks(vec![], None);
        assert!(p.recovered.is_empty());
    }

    #[test]
    fn shuffled_refresh_and_empty_queue_keep_navigation_valid() {
        let mut p = queue();
        p.set_shuffle(true);
        let track = p.select(3).unwrap().clone();
        p.set_tracks(vec![track.clone()], Some("3"));
        assert_eq!(p.current(), Some(&track));
        assert!(!p.can_advance_after_end());
        p.cycle_repeat();
        assert_eq!(p.advance(true), Some(&track));
        p.set_tracks(vec![], None);
        assert!(p.current().is_none());
        assert!(p.previous().is_none());
        p.set_shuffle(false);
        assert_eq!(p.order.capacity(), 0);
    }

    #[test]
    fn repeat_modes_respect_manual_and_automatic_navigation() {
        let mut p = queue();
        assert_eq!(p.advance(false).unwrap().uri, "1");
        p.cycle_repeat(); // All
        p.cycle_repeat(); // One
        assert_eq!(p.advance(true).unwrap().uri, "1");
        assert_eq!(p.advance(false).unwrap().uri, "2");
        p.cycle_repeat(); // Off
        assert_eq!(p.advance(true).unwrap().uri, "3");
        assert!(!p.can_advance_after_end());
        assert!(p.advance(true).is_none());
        p.cycle_repeat(); // All
        assert_eq!(p.advance(true).unwrap().uri, "0");
    }

    #[test]
    fn shuffle_visits_every_track_once_before_wrapping() {
        let mut p = queue();
        p.set_shuffle(true);
        let mut seen = std::collections::HashSet::new();
        seen.insert(p.current().unwrap().uri.clone());
        while let Some(t) = p.advance(true) {
            assert!(seen.insert(t.uri.clone()));
        }
        assert_eq!(seen.len(), 4);
    }

    #[test]
    fn rescan_preserves_current_uri_and_handles_empty_library() {
        let mut p = queue();
        p.select(2);
        let track = p.current().unwrap().clone();
        p.set_tracks(vec![track.clone()], Some("2"));
        assert_eq!(p.current(), Some(&track));
        p.set_tracks(vec![], Some("2"));
        assert!(p.current().is_none());
        assert!(p.advance(true).is_none());
        assert!(p.previous().is_none());
    }
}
