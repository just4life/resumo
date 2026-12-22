//! Preferences for consecutive files in one folder. Nothing is written to disk.
use std::time::{Duration, Instant};

use egui::Rect;

use crate::playlist::{Playlist, Repeat};
use crate::vlc::Track;

/// Only file-like sources have meaningful parent directories. In particular,
/// two YouTube links or content-provider IDs are not necessarily related.
fn folder(location: &str) -> Option<&str> {
    let path = if let Some((scheme, _)) = location.split_once("://") {
        match scheme.to_ascii_lowercase().as_str() {
            "file" | "smb" | "nfs" | "ftp" | "sftp" => location.split(['?', '#']).next()?,
            _ => return None,
        }
    } else {
        location
    };
    let (parent, file) = path.rsplit_once('/')?;
    (!file.is_empty() && !parent.ends_with(":/")).then_some(parent)
}

#[derive(Default)]
pub(crate) struct Session {
    folder: Option<String>,
    pub audio: Preference,
    pub subtitles: Preference,
    pub bars: BarCache,
}

impl Session {
    pub fn open(&mut self, location: &str) {
        let next = folder(location);
        if next.is_none() || next != self.folder.as_deref() {
            *self = Self { folder: next.map(str::to_owned), ..Self::default() };
        }
        self.audio.arm();
        self.subtitles.arm();
        self.bars.size = None;
        self.bars.preview = None;
    }
}

#[derive(Default)]
pub(crate) struct Preference {
    choice: Option<Choice>,
    armed: bool,
    retry: Option<(Instant, Instant)>,
}

enum Choice {
    Off,
    Track { name: String, language: Option<String>, index: usize },
}

// VLC generates names like "Track 2 - [Russian]". Its number and ES id
// can both change when a different episode has another track order.
fn label(name: &str) -> String {
    let name = name.trim().to_lowercase();
    for prefix in ["track ", "дорожка "] {
        if let Some(rest) = name.strip_prefix(prefix) {
            let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            if tail != rest {
                return tail.trim_start_matches([' ', '-']).to_owned();
            }
        }
    }
    name
}

impl Choice {
    fn from_tracks(tracks: &[Track], id: i32) -> Option<Self> {
        if id == -1 {
            return Some(Self::Off);
        }
        let (index, t) = tracks.iter().filter(|t| t.id >= 0).enumerate().find(|(_, t)| t.id == id)?;
        Some(Self::Track { name: label(&t.name), language: t.language.clone(), index })
    }

    fn matching(&self, tracks: &[Track], last_attempt: bool) -> Option<i32> {
        let Self::Track { name, language, index } = self else {
            return tracks.iter().any(|t| t.id >= 0).then_some(-1);
        };
        let available = || tracks.iter().filter(|t| t.id >= 0).enumerate();
        let mut exact =
            available().filter(|(_, t)| label(&t.name) == *name && !matches!((language, &t.language), (Some(a), Some(b)) if a != b));
        if let Some((i, t)) = exact.next() {
            // An anonymous track has no identity beyond its ordinal.
            if i == *index || (!name.is_empty() && exact.clone().next().is_none()) {
                return Some(t.id);
            }
            if let Some((_, same)) = exact.find(|(i, _)| i == index) {
                return Some(same.id);
            }
        }
        // Wait for late tracks before accepting the language alone. Don't
        // choose an arbitrary dub when several share that language.
        if last_attempt && language.is_some() {
            let mut same = available().filter(|(_, t)| t.language == *language);
            let (_, t) = same.next()?;
            return same.next().is_none().then_some(t.id);
        }
        None
    }
}

impl Preference {
    pub fn remember(&mut self, tracks: &[Track], id: i32) {
        *self = Self { choice: Choice::from_tracks(tracks, id), ..Self::default() };
    }

    fn arm(&mut self) {
        self.armed = self.choice.is_some();
        self.retry = None;
    }

    /// The first Playing event starts a bounded search. Resuming after a
    /// pause never re-arms a choice or overrides a new manual selection.
    pub fn playing(&mut self, now: Instant) {
        if std::mem::take(&mut self.armed) {
            self.retry = Some((now, now + Duration::from_secs(5)));
        }
    }

    pub fn poll(&mut self, now: Instant, tracks: impl FnOnce() -> Vec<Track>, apply: impl FnOnce(i32) -> bool) {
        let Some((next, until)) = self.retry else { return };
        if now < next {
            return;
        }
        let last = now >= until;
        let done = self.choice.as_ref().and_then(|c| c.matching(&tracks(), last)).is_some_and(apply);
        self.retry = (!done && !last).then_some((now + Duration::from_millis(250), until));
    }
}

type Size = (u32, u32);

#[derive(Default)]
pub(crate) struct BarCache {
    confirmed: Option<(Size, Rect)>,
    pub size: Option<Size>,
    pub preview: Option<Rect>,
}

impl BarCache {
    /// Called only with a real size from the new decoder, never the previous
    /// frame's display rectangle. A preview is not itself a measurement.
    pub fn resize(&mut self, size: Size) -> Option<Rect> {
        self.size = Some(size);
        self.preview = self.confirmed.filter(|(old, _)| *old == size).map(|(_, rect)| rect);
        self.preview
    }

    pub fn confirm(&mut self, rect: Rect) {
        self.confirmed = self.size.map(|s| (s, rect));
        self.preview = None;
    }
}

pub(crate) fn confirms_preview(preview: Rect, samples: &[Rect]) -> bool {
    samples.len() >= 2 && samples.iter().all(|r| (r.min - preview.min).length() < 0.01 && (r.max - preview.max).length() < 0.01)
}

const CREDITS_MS: i64 = 18_000;

pub(crate) fn next_episode(playlist: &Playlist, time: i64, length: Option<i64>) -> Option<usize> {
    let length = length?;
    if length <= CREDITS_MS || !(1..=CREDITS_MS).contains(&(length - time)) || playlist.shuffle || playlist.repeat == Repeat::One {
        return None;
    }
    let next = playlist.current? + 1;
    (next < playlist.items.len()).then_some(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    fn track(id: i32, name: &str, language: &str) -> Track {
        Track { id, name: name.into(), language: (!language.is_empty()).then(|| language.to_owned()) }
    }

    fn bars(y: f32) -> Rect {
        Rect::from_min_max(pos2(0., y), pos2(1., 1. - y))
    }

    #[test]
    fn audio_by_name_even_if_ids_and_order_change() {
        let first = [track(1, "Studio A", "rus"), track(2, "Studio B", "rus")];
        let choice = Choice::from_tracks(&first, 2).unwrap();
        let second = [track(7, "STUDIO B ", "rus"), track(2, "Studio A", "rus")];
        assert_eq!(choice.matching(&second, false), Some(7));
        assert_eq!(choice.matching(&[track(2, "Studio B", "eng")], true), None);
    }

    #[test]
    fn duplicate_names_prefer_matching_ordinal_and_retry_a_failed_switch() {
        let tracks = || vec![track(3, "Русский", "rus"), track(7, "Русский", "rus")];
        let mut p = Preference::default();
        p.remember(&tracks(), 7);
        p.arm();
        let now = Instant::now();
        p.playing(now);
        let mut attempts = Vec::new();
        for delay in [0, 100, 250, 500] {
            p.poll(now + Duration::from_millis(delay), tracks, |id| {
                attempts.push(id);
                attempts.len() == 2
            });
        }
        assert_eq!(attempts, [7, 7]);
    }

    #[test]
    fn language_fallback_waits_and_requires_unique_match() {
        let choice = Choice::from_tracks(&[track(1, "Dub", "rus")], 1).unwrap();
        let tracks = [track(2, "Дубляж", "rus"), track(3, "Комментарии", "rus")];
        assert_eq!(choice.matching(&tracks[..1], false), None);
        assert_eq!(choice.matching(&tracks[..1], true), Some(2));
        assert_eq!(choice.matching(&tracks, true), None);
        assert_eq!(choice.matching(&[], true), None);
    }

    #[test]
    fn generated_labels_keep_language_and_anonymous_tracks_use_ordinal() {
        let choice = Choice::from_tracks(&[track(3, "Track 1 - [Russian]", "")], 3).unwrap();
        assert_eq!(choice.matching(&[track(5, "Track 2 - [Russian]", "")], false), Some(5));
        let tracks = [track(-1, "Off", ""), track(7, "Track 7", ""), track(9, "Track 9", "")];
        let choice = Choice::from_tracks(&tracks, 9).unwrap();
        assert_eq!(choice.matching(&[track(9, "Track 1", ""), track(8, "Track 2", "")], false), Some(8));
        assert_eq!(choice.matching(&[track(9, "Track 1", "")], true), None);
    }

    #[test]
    fn disabled_subtitles_survive_late_discovery_and_pause() {
        let mut session = Session::default();
        session.open("/series/a.mkv");
        session.subtitles.remember(&[], -1);
        session.open("/series/b.mkv");
        let p = &mut session.subtitles;
        let now = Instant::now();
        p.poll(now, || panic!("before Playing"), |_| false);
        p.playing(now);
        p.poll(now, Vec::new, |_| panic!("no tracks yet"));
        p.poll(now, || panic!("polled twice"), |_| false);
        let mut selected = None;
        p.poll(
            now + Duration::from_secs(1),
            || vec![track(3, "Forced", "")],
            |id| {
                selected = Some(id);
                true
            },
        );
        assert_eq!(selected, Some(-1));
        p.playing(now + Duration::from_secs(2));
        p.poll(now + Duration::from_secs(3), || panic!("resumed"), |_| false);
    }

    #[test]
    fn manual_change_cancels_pending_restore_and_timeout_bounds_retries() {
        let mut p = Preference::default();
        let now = Instant::now();
        p.remember(&[], -1);
        p.arm();
        p.playing(now);
        let tracks = || vec![track(1, "English", "eng")];
        p.poll(now, tracks, |_| false);
        p.remember(&tracks(), 1);
        p.poll(now + Duration::from_secs(1), || panic!("manual choice"), |_| false);
        p.arm();
        p.playing(now);
        p.poll(now + Duration::from_secs(5), Vec::new, |_| panic!("missing"));
        p.poll(now + Duration::from_secs(6), || panic!("too late"), |_| false);
    }

    #[test]
    fn share_and_resolution_gate_preview_and_folder_bounds_both_preferences() {
        let mut session = Session::default();
        let size = (3840, 2160);
        session.open("smb://nas/show/1.mkv?key=one");
        session.audio.remember(&[track(2, "Studio", "rus")], 2);
        session.subtitles.remember(&[], -1);
        assert_eq!(session.bars.resize(size), None);
        session.bars.confirm(bars(0.1));
        session.open("smb://nas/show/2.mkv?key=two");
        assert_eq!(session.bars.size, None);
        assert_eq!(session.bars.resize(size), Some(bars(0.1)));
        assert!(session.audio.armed && session.subtitles.armed);
        assert_eq!(session.bars.resize((1920, 1080)), None);
        session.open("smb://other/show/3.mkv");
        assert_eq!(session.bars.resize(size), None);
        assert!(!session.audio.armed && !session.subtitles.armed);
        assert_ne!(folder("/shows/a/1.mkv"), folder("/shows/b/2.mkv"));
        assert_eq!(folder("https://youtube.com/watch?v=x"), None);
        assert_eq!(folder("content://provider/file"), None);
    }

    #[test]
    fn only_two_consistent_samples_can_shorten_a_probe() {
        let cached = bars(0.1);
        assert!(!confirms_preview(cached, &[]));
        assert!(!confirms_preview(cached, &[cached]));
        assert!(confirms_preview(cached, &[cached, bars(0.104)]));
        assert!(!confirms_preview(cached, &[cached, bars(0.)]));
        assert!(!confirms_preview(cached, &[bars(0.18), cached, cached]));
        let mut cache = BarCache::default();
        cache.resize((1280, 720));
        cache.confirm(cached);
        cache.confirm(bars(0.));
        assert_eq!(cache.resize((1280, 720)), Some(bars(0.)));
    }

    #[test]
    fn credits_only_offer_an_actual_next_item_and_never_wrap() {
        let mut p = Playlist::default();
        p.add_location("/show/1.mkv");
        p.add_location("/show/2.mkv");
        p.current = Some(0);
        assert_eq!(next_episode(&p, 41_999, Some(60_000)), None);
        assert_eq!(next_episode(&p, 42_000, Some(60_000)), Some(1));
        assert_eq!(next_episode(&p, 59_999, Some(60_000)), Some(1));
        assert_eq!(next_episode(&p, 60_000, Some(60_000)), None);
        assert_eq!(next_episode(&p, 50_000, None), None);
        assert_eq!(next_episode(&p, 100, Some(10_000)), None);
        p.shuffle = true;
        assert_eq!(next_episode(&p, 50_000, Some(60_000)), None);
        p.shuffle = false;
        p.repeat = Repeat::One;
        assert_eq!(next_episode(&p, 50_000, Some(60_000)), None);
        p.repeat = Repeat::All;
        assert_eq!(next_episode(&p, 50_000, Some(60_000)), Some(1));
        p.current = Some(1);
        assert_eq!(next_episode(&p, 50_000, Some(60_000)), None);
    }
}
