//! Small on-disk memory: where each video was stopped, plus a few settings.
//!
//! Files live in the per-user config folder (`%APPDATA%\Resumo Beta`,
//! `~/Library/Application Support/Resumo Beta` or `~/.config/resumo-beta`):
//! `positions.tsv` holds `milliseconds<TAB>location` lines, newest last, and
//! `settings.txt` holds `key=value` lines.

use std::path::PathBuf;
#[path = "../../shared/writer.rs"]
mod writer;
const POSITIONS: u8 = 1;
const SETTINGS: u8 = 2;

/// How many videos to remember positions for.
const MAX_POSITIONS: usize = 500;
/// Positions this close to the start are not worth resuming.
const MIN_RESUME_MS: i64 = 5_000;
/// Positions this close to the end count as "watched to the end"
/// (or the last tenth, for short clips).
const END_MARGIN_MS: i64 = 15_000;

pub fn config_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    // The beta must never take over the stable or legacy profile.
    if cfg!(windows) {
        env("APPDATA").map(|d| d.join("Resumo Beta"))
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support/Resumo Beta"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config"))).map(|d| d.join("resumo-beta"))
    }
}

#[derive(Default)]
pub struct Store {
    dir: Option<PathBuf>,
    positions: Vec<(String, i64)>,
    pub volume: Option<i32>,
    pub audio_device: Option<String>,
    /// The proxy to go through instead of the system's: `host:port` or
    /// `http://user:password@host:port`. Written by hand.
    pub proxy: Option<String>,
    /// The user turned off the chat shown with Twitch streams.
    pub chat_off: bool,
    /// The user turned off our HDR → SDR conversion.
    pub hdr_off: bool,
    /// Brightness of converted HDR video, percent (100 = default).
    pub hdr_brightness: Option<i32>,
    /// Subtitle text size, percent.
    pub subtitle_scale: Option<i32>,
    /// Subtitle lift as a share of the picture height.
    pub subtitle_lift: Option<f32>,
    dirty: u8,
    writer: writer::Writer,
}

impl Store {
    pub fn load() -> Self {
        Self::load_from(config_dir())
    }

    pub fn load_from(dir: Option<PathBuf>) -> Self {
        let mut store = Self { dir, ..Default::default() };
        let Some(dir) = store.dir.clone() else { return store };
        if let Ok(text) = std::fs::read_to_string(dir.join("positions.tsv")) {
            for line in text.lines() {
                if let Some((ms, loc)) = line.split_once('\t') {
                    if let Ok(ms) = ms.parse() {
                        store.positions.push((loc.to_owned(), ms));
                    }
                }
            }
        }
        if let Ok(text) = std::fs::read_to_string(dir.join("settings.txt")) {
            for line in text.lines() {
                match line.split_once('=') {
                    Some(("volume", v)) => store.volume = v.trim().parse().ok(),
                    Some(("audio_device", v)) if !v.is_empty() => store.audio_device = Some(v.to_owned()),
                    Some(("proxy", v)) if !v.trim().is_empty() => store.proxy = Some(v.trim().to_owned()),
                    Some(("twitch_chat", v)) => store.chat_off = v.trim() == "off",
                    Some(("hdr_to_sdr", v)) => store.hdr_off = v.trim() == "off",
                    Some(("hdr_brightness", v)) => store.hdr_brightness = v.trim().parse().ok(),
                    Some(("subtitle_scale", v)) => store.subtitle_scale = v.trim().parse().ok(),
                    Some(("subtitle_lift", v)) => store.subtitle_lift = v.trim().parse().ok().filter(|f: &f32| f.is_finite()),
                    _ => {}
                }
            }
        }
        store
    }

    /// Saved position for `location`, if it is worth resuming from.
    pub fn position(&self, location: &str) -> Option<i64> {
        self.positions.iter().rev().find(|(l, _)| l == location).map(|&(_, ms)| ms)
    }

    /// Remembers where `location` was stopped. Positions near the start or the
    /// end (`length` known) clear the entry instead.
    pub fn set_position(&mut self, location: &str, ms: i64, length: Option<i64>) {
        let finished = length.is_some_and(|len| ms >= len - END_MARGIN_MS.min(len / 10));
        if ms < MIN_RESUME_MS || finished {
            self.forget(location);
            return;
        }
        if self.positions.last().is_some_and(|(l, old)| l == location && (old - ms).abs() < 1000) {
            return;
        }
        self.positions.retain(|(l, _)| l != location);
        self.positions.push((location.to_owned(), ms));
        if self.positions.len() > MAX_POSITIONS {
            self.positions.remove(0);
        }
        self.dirty |= POSITIONS;
    }

    pub fn forget(&mut self, location: &str) {
        let before = self.positions.len();
        self.positions.retain(|(l, _)| l != location);
        if self.positions.len() != before {
            self.dirty |= POSITIONS;
        }
    }

    pub fn set_volume(&mut self, volume: i32) {
        if self.volume != Some(volume) {
            self.volume = Some(volume);
            self.dirty |= SETTINGS;
        }
    }

    pub fn set_chat_off(&mut self, off: bool) {
        if self.chat_off != off {
            self.chat_off = off;
            self.dirty |= SETTINGS;
        }
    }

    pub fn set_audio_device(&mut self, device: Option<String>) {
        if self.audio_device != device {
            self.audio_device = device;
            self.dirty |= SETTINGS;
        }
    }

    pub fn set_hdr_off(&mut self, off: bool) {
        if self.hdr_off != off {
            self.hdr_off = off;
            self.dirty |= SETTINGS;
        }
    }

    pub fn set_hdr_brightness(&mut self, percent: i32) {
        if self.hdr_brightness != Some(percent) {
            self.hdr_brightness = Some(percent);
            self.dirty |= SETTINGS;
        }
    }

    pub fn set_subtitle_scale(&mut self, percent: i32) {
        if self.subtitle_scale != Some(percent) {
            self.subtitle_scale = Some(percent);
            self.dirty |= SETTINGS;
        }
    }

    pub fn set_subtitle_lift(&mut self, lift: f32) {
        if self.subtitle_lift != Some(lift) {
            self.subtitle_lift = Some(lift);
            self.dirty |= SETTINGS;
        }
    }

    pub fn save(&mut self) { self.flush(false); }
    pub fn save_async(&mut self) { self.flush(true); }

    fn flush(&mut self, background: bool) {
        if !self.writer.ready(!background, &mut self.dirty) || self.dirty == 0 { return; }
        let Some(dir) = &self.dir else { return };
        let mut batch = Vec::new();
        if self.dirty & POSITIONS != 0 {
            let mut positions = String::new();
            for (loc, ms) in &self.positions {
                // A location with a newline could not be read back; skip it.
                if !loc.contains(['\n', '\r']) {
                    positions.push_str(&format!("{ms}\t{loc}\n"));
                }
            }
            batch.push((POSITIONS, dir.join("positions.tsv"), positions));
        }
        if self.dirty & SETTINGS != 0 {
            let mut settings = String::new();
            if let Some(v) = self.volume {
                settings.push_str(&format!("volume={v}\n"));
            }
            if let Some(d) = &self.audio_device {
                settings.push_str(&format!("audio_device={d}\n"));
            }
            if let Some(p) = &self.proxy {
                settings.push_str(&format!("proxy={p}\n"));
            }
            if self.chat_off {
                settings.push_str("twitch_chat=off\n");
            }
            if self.hdr_off {
                settings.push_str("hdr_to_sdr=off\n");
            }
            if let Some(b) = self.hdr_brightness {
                settings.push_str(&format!("hdr_brightness={b}\n"));
            }
            if let Some(p) = self.subtitle_scale {
                settings.push_str(&format!("subtitle_scale={p}\n"));
            }
            if let Some(l) = self.subtitle_lift {
                settings.push_str(&format!("subtitle_lift={l}\n"));
            }
            batch.push((SETTINGS, dir.join("settings.txt"), settings));
        }
        self.dirty = self.writer.submit(batch, background);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_saves_are_ordered_and_independent() {
        let dir = std::env::temp_dir().join(format!("resumo-write-{}", std::process::id()));
        let mut s = Store::load_from(Some(dir.clone()));
        s.set_position("video", 12000, None);
        s.save_async();
        s.set_position("video", 17000, None);
        s.save();
        assert_eq!(Store::load_from(Some(dir.clone())).position("video"), Some(17000));
        assert!(!dir.join("settings.txt").exists());
        s.set_volume(72);
        s.save();
        assert_eq!(Store::load_from(Some(dir.clone())).volume, Some(72));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn positions_round_trip_and_rules() {
        let dir = std::env::temp_dir().join(format!("resumo-store-{}", std::process::id()));
        let mut s = Store::load_from(Some(dir.clone()));
        s.set_position("/v/a.mkv", 60_000, Some(600_000));
        s.set_position("/v/b.mkv", 2_000, Some(600_000)); // too early: not stored
        s.set_position("/v/c.mkv", 595_000, Some(600_000)); // near the end: not stored
        s.set_volume(65);
        s.set_audio_device(Some("hw:1,0".into()));
        s.set_hdr_off(true);
        s.set_hdr_brightness(85);
        s.set_subtitle_scale(150);
        s.set_subtitle_lift(0.125);
        s.save();

        let mut t = Store::load_from(Some(dir.clone()));
        assert_eq!(t.position("/v/a.mkv"), Some(60_000));
        assert_eq!(t.position("/v/b.mkv"), None);
        assert_eq!(t.position("/v/c.mkv"), None);
        assert_eq!(t.volume, Some(65));
        assert_eq!(t.audio_device.as_deref(), Some("hw:1,0"));
        assert!(t.hdr_off);
        assert_eq!(t.hdr_brightness, Some(85));
        assert_eq!(t.subtitle_scale, Some(150));
        assert_eq!(t.subtitle_lift, Some(0.125));

        // Watching to the end forgets the saved position.
        t.set_position("/v/a.mkv", 599_000, Some(600_000));
        assert_eq!(t.position("/v/a.mkv"), None);
        std::fs::remove_dir_all(dir).ok();
    }
}
