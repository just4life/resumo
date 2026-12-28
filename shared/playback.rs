//! Lazily read each value once per UI pass. The guard does not borrow
//! PlayerApp, so early returns and modal overlays also end the snapshot.
use std::cell::Cell;
use std::rc::Rc;

#[derive(Default, Clone, Copy)]
pub struct Values {
    pub is_playing: Option<bool>,
    pub is_seekable: Option<bool>,
    pub length: Option<Option<i64>>,
    pub time: Option<i64>,
    pub position: Option<f32>,
    pub audio_track: Option<i32>,
    pub subtitle_track: Option<i32>,
    #[cfg(target_os = "android")]
    pub video_size: Option<Option<(u32, u32)>>,
}

#[derive(Default)]
pub struct Snapshot(Rc<Cell<Option<Values>>>);
pub struct Pass(Rc<Cell<Option<Values>>>);

impl Snapshot {
    pub fn begin(&self) -> Pass {
        self.0.set(Some(Values::default()));
        Pass(self.0.clone())
    }
    pub fn invalidate(&self) {
        if self.0.get().is_some() { self.0.set(Some(Values::default())); }
    }
    pub fn read<T: Copy>(&self, field: fn(&mut Values) -> &mut Option<T>, get: impl FnOnce() -> T) -> T {
        let Some(mut values) = self.0.get() else { return get(); };
        let slot = field(&mut values);
        if let Some(v) = *slot { return v; }
        let value = get();
        *slot = Some(value);
        self.0.set(Some(values));
        value
    }
}

impl Drop for Pass {
    fn drop(&mut self) { self.0.set(None); }
}

#[test]
fn invalidation_and_scope() {
    let s = Snapshot::default();
    {
        let _guard = s.begin();
        assert_eq!(s.read(|v| &mut v.time, || 1), 1);
        assert_eq!(s.read(|v| &mut v.time, || 2), 1);
        s.invalidate();
        assert_eq!(s.read(|v| &mut v.time, || 3), 3);
    }
    assert_eq!(s.read(|v| &mut v.time, || 4), 4);
}
