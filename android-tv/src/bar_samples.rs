use egui::{pos2, Rect};

/// The bars all the pictures have: per side, the thinnest seen at least
/// twice. Dark scenes only ever look like thicker bars, and one picture
/// with a long subtitle line in the bar doesn't undo the rest. `None` from
/// fewer than two pictures.
pub(crate) fn settle(seen: &[Rect]) -> Option<Rect> {
    if seen.len() < 2 {
        return None;
    }
    let side = |f: fn(&Rect) -> f32| {
        let mut v: Vec<f32> = seen.iter().map(f).collect();
        v.sort_by(f32::total_cmp);
        v.windows(2).find(|w| w[1] - w[0] < 0.01).map_or(0.0, |w| w[0])
    };
    let h = side(|r| r.min.x);
    let v = side(|r| r.min.y);
    Some(Rect::from_min_max(pos2(h, v), pos2(1.0 - h, 1.0 - v)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(h: f32, v: f32) -> Rect {
        Rect::from_min_max(pos2(h, v), pos2(1.0 - h, 1.0 - v))
    }

    #[test]
    fn thinnest_seen_twice() {
        // Letterboxed throughout, with a dark scene that looked like pillarbox too.
        let r = settle(&[bars(0.0, 0.06), bars(0.13, 0.06), bars(0.0, 0.06), bars(0.0, 0.2)]).unwrap();
        assert_eq!((r.min.x, r.min.y), (0.0, 0.06));
        // A long subtitle line in the lower bar, once.
        let r = settle(&[bars(0.0, 0.06), bars(0.0, 0.0), bars(0.0, 0.065)]).unwrap();
        assert_eq!(r.min.y, 0.06);
        // Two pictures that don't agree: no bars.
        assert_eq!(settle(&[bars(0.0, 0.1), bars(0.0, 0.2)]).unwrap().min.y, 0.0);
        // One picture can't tell.
        assert_eq!(settle(&[bars(0.0, 0.1)]), None);
        assert_eq!(settle(&[]), None);
    }
}
