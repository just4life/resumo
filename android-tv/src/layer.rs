//! Video geometry and the timing of the first zoom on Android TV.

use std::time::{Duration, Instant};

/// Some TVs only apply a resize once the new decoder is running.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LayerZoomSync {
    Idle,
    WaitForPlayback(Option<Instant>),
    HoldFitUntil(Instant),
}

impl LayerZoomSync {
    /// Count only uninterrupted playback with a known picture size. Some
    /// streams have no usable clock, so give them a bounded fallback.
    pub(crate) fn update(&mut self, now: Instant, playing_picture: bool, clock_started_or_live: bool) {
        use LayerZoomSync::*;
        *self = match *self {
            Idle => Idle,
            _ if !playing_picture => WaitForPlayback(None),
            WaitForPlayback(seen) => {
                let first = seen.unwrap_or(now);
                if clock_started_or_live || now.duration_since(first) >= Duration::from_secs(2) {
                    HoldFitUntil(now + Duration::from_millis(800))
                } else {
                    WaitForPlayback(Some(first))
                }
            }
            HoldFitUntil(until) if now >= until => Idle,
            hold => hold,
        };
    }
}

/// The top left visible part of a padded frame and its sample aspect ratio.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VideoLayout {
    pub width: i32,
    pub height: i32,
    pub visible_width: i32,
    pub visible_height: i32,
    pub sar: (i32, i32),
}

impl VideoLayout {
    /// The listener can still describe the previous file while opening.
    pub(crate) fn matches(&self, (w, h): (u32, u32)) -> bool {
        self.visible_width > 0
            && self.visible_height > 0
            && self.width >= self.visible_width
            && self.height >= self.visible_height
            && (self.visible_width as u32..=self.width as u32).contains(&w)
            && (self.visible_height as u32..=self.height as u32).contains(&h)
    }

    pub(crate) fn visible(&self) -> (f32, f32) {
        (self.visible_width as f32 / self.width as f32, self.visible_height as f32 / self.height as f32)
    }

    pub(crate) fn picture_size(&self) -> (f32, f32) {
        let (num, den) = self.sar;
        let sar = if num > 0 && den > 0 { num as f32 / den as f32 } else { 1.0 };
        (self.visible_width as f32 * sar, self.visible_height as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::{LayerZoomSync::*, *};

    #[test]
    fn slow_open_and_pause_do_not_consume_the_hold() {
        let start = Instant::now();
        let mut zoom = WaitForPlayback(None);
        zoom.update(start, false, false);
        let playing = start + Duration::from_secs(12);
        zoom.update(playing, true, true);
        zoom.update(playing + Duration::from_millis(799), true, true);
        assert!(matches!(zoom, HoldFitUntil(_)));
        zoom.update(playing + Duration::from_millis(800), false, true);
        assert_eq!(zoom, WaitForPlayback(None));
        let resumed = playing + Duration::from_secs(5);
        zoom.update(resumed, true, true);
        assert_eq!(zoom, HoldFitUntil(resumed + Duration::from_millis(800)));
        zoom.update(resumed + Duration::from_millis(800), true, true);
        assert_eq!(zoom, Idle);
        zoom.update(resumed + Duration::from_secs(1), false, false);
        assert_eq!(zoom, Idle);
    }

    #[test]
    fn missing_clock_falls_back_only_after_continuous_playback() {
        let start = Instant::now();
        let mut zoom = WaitForPlayback(None);
        zoom.update(start, true, false);
        zoom.update(start + Duration::from_secs(1), false, false);
        let resumed = start + Duration::from_secs(5);
        zoom.update(resumed, true, false);
        zoom.update(resumed + Duration::from_millis(1999), true, false);
        assert_eq!(zoom, WaitForPlayback(Some(resumed)));
        zoom.update(resumed + Duration::from_secs(2), true, false);
        assert_eq!(zoom, HoldFitUntil(resumed + Duration::from_millis(2800)));
    }

    #[test]
    fn padding_and_pixel_shape_are_independent() {
        let layout = VideoLayout { width: 736, height: 576, visible_width: 720, visible_height: 576, sar: (64, 45) };
        assert!(layout.matches((720, 576)));
        assert!(layout.matches((736, 576)));
        assert!(!layout.matches((1920, 1080)));
        assert_eq!(layout.visible(), (720.0 / 736.0, 1.0));
        assert_eq!(layout.picture_size(), (1024.0, 576.0));
        assert_eq!(VideoLayout { sar: (1, 0), ..layout }.picture_size(), (720.0, 576.0));
        assert!(!VideoLayout { visible_height: 0, ..layout }.matches((720, 576)));
        assert!(!VideoLayout { width: 700, ..layout }.matches((720, 576)));
    }
}
