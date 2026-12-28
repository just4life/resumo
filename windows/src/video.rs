//! Receives decoded frames from libVLC's video thread and hands the newest
//! one to the UI thread.

use std::cell::UnsafeCell;
use std::ffi::{c_char, c_uint, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::vlc::{PlayerHandle, VideoCallbacks};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PixelFormat {
    /// 8-bit RGBA, converted by libVLC. Fine for SDR video.
    #[default]
    Rgba,
    /// 10-bit 4:2:0 YUV as it comes from the decoder: a plane of 16-bit Y
    /// samples followed by a half-size plane of interleaved 16-bit U, V.
    /// Values sit in the high bits. Used for HDR, which we convert ourselves.
    P010,
}

/// The latest finished frame, tightly packed.
#[derive(Default)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
    /// Incremented on every new frame so the UI knows when to re-upload.
    pub serial: u64,
}

impl Frame {
    /// Y and interleaved UV planes of a P010 frame.
    pub fn p010_planes(&self) -> (&[u8], &[u8]) {
        self.pixels.split_at(self.width * self.height * 2)
    }
}

/// Size of the chroma plane of a 4:2:0 picture.
pub fn chroma_size(width: usize, height: usize) -> (usize, usize) {
    (width.div_ceil(2), height.div_ceil(2))
}

struct Layout {
    width: usize,
    height: usize,
    format: PixelFormat,
    pitches: [usize; 2],
    /// Offset of the second plane in `back`.
    plane1: usize,
}

pub struct VideoSink {
    /// Buffer libVLC decodes into. Only touched on the video thread, between
    /// the format, lock, unlock and display callbacks, which libVLC serialises.
    back: UnsafeCell<Vec<u8>>,
    layout: UnsafeCell<Layout>,
    front: Mutex<Arc<Frame>>,
    // Used only by display_cb, like back. While a reader holds a snapshot
    // the callback can publish the next frame without waiting for OpenGL.
    spare: UnsafeCell<Vec<u8>>,
    /// Ask libVLC for P010 instead of RGBA from the next format negotiation.
    want_p010: AtomicBool,
    player: OnceLock<PlayerHandle>,
    repaint: Box<dyn Fn() + Send + Sync>,
}

// SAFETY: `back` and `layout` are only accessed from libVLC's (single) video
// output thread; everything shared with the UI goes through `front`.
unsafe impl Sync for VideoSink {}
unsafe impl Send for VideoSink {}

fn align(v: usize, to: usize) -> usize {
    v.div_ceil(to) * to
}

impl VideoSink {
    pub fn new(repaint: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            back: UnsafeCell::new(Vec::new()),
            layout: UnsafeCell::new(Layout {
                width: 0,
                height: 0,
                format: PixelFormat::Rgba,
                pitches: [0; 2],
                plane1: 0,
            }),
            front: Mutex::new(Arc::default()),
            spare: UnsafeCell::new(Vec::new()),
            want_p010: AtomicBool::new(false),
            player: OnceLock::new(),
            repaint: Box::new(repaint),
        }
    }

    /// Picks the format for the next media; takes effect when libVLC sets up
    /// its video output, i.e. call it before starting playback.
    pub fn set_format(&self, format: PixelFormat) {
        self.want_p010.store(format == PixelFormat::P010, Ordering::SeqCst);
    }

    /// The player feeding this sink; used to learn the real picture size.
    pub fn set_player(&self, player: PlayerHandle) {
        let _ = self.player.set(player);
    }

    /// Runs `f` with the current frame.
    pub fn with_frame<R>(&self, f: impl FnOnce(&Frame) -> R) -> R {
        let frame = self.snapshot();
        f(&frame)
    }

    pub fn snapshot(&self) -> Arc<Frame> {
        self.front.lock().unwrap().clone()
    }

    /// Forgets the current picture (used when playback stops).
    pub fn clear(&self) {
        let mut front = self.front.lock().unwrap();
        *front = Arc::new(Frame { serial: front.serial.wrapping_add(1), ..Default::default() });
    }

    /// Callback table pointing at `self`; `self` must outlive the player.
    pub fn callbacks(&self) -> VideoCallbacks {
        VideoCallbacks {
            format: format_cb,
            cleanup: Some(cleanup_cb),
            lock: lock_cb,
            unlock: None,
            display: Some(display_cb),
            opaque: self as *const Self as *mut c_void,
        }
    }
}

unsafe extern "C" fn format_cb(
    opaque: *mut *mut c_void,
    chroma: *mut c_char,
    width: *mut c_uint,
    height: *mut c_uint,
    pitches: *mut c_uint,
    lines: *mut c_uint,
) -> c_uint {
    let sink = &*(*opaque as *const VideoSink);
    // libVLC offers the decoder's buffer size, padded to a multiple of 16 or
    // 32 rows (1080 becomes 1088), and would stretch the picture to fill it.
    // Ask for the real size instead.
    if let Some((vw, vh)) = sink.player.get().and_then(|p| p.video_size()) {
        if vw <= *width && vh <= *height {
            *width = vw;
            *height = vh;
        }
    }
    let w = *width as usize;
    let h = *height as usize;
    if w == 0 || h == 0 {
        return 0;
    }
    let format = if sink.want_p010.load(Ordering::SeqCst) { PixelFormat::P010 } else { PixelFormat::Rgba };
    let fourcc = match format {
        PixelFormat::Rgba => b"RGBA",
        PixelFormat::P010 => b"P010",
    };
    std::ptr::copy_nonoverlapping(fourcc.as_ptr() as *const c_char, chroma, 4);
    // VLC's converters like 32-byte aligned rows and a few spare lines.
    let rows = align(h, 32);
    let (pitches_px, lines_px) = match format {
        PixelFormat::Rgba => ([align(w * 4, 32), 0], [rows, 0]),
        PixelFormat::P010 => {
            let (cw, _) = chroma_size(w, h);
            ([align(w * 2, 32), align(cw * 4, 32)], [rows, rows / 2])
        }
    };
    let pitches = std::slice::from_raw_parts_mut(pitches, 2);
    let lines = std::slice::from_raw_parts_mut(lines, 2);
    let planes = if format == PixelFormat::P010 { 2 } else { 1 };
    for i in 0..planes {
        pitches[i] = pitches_px[i] as c_uint;
        lines[i] = lines_px[i] as c_uint;
    }
    let plane1 = pitches_px[0] * lines_px[0];
    let back = &mut *sink.back.get();
    back.clear();
    back.resize(plane1 + pitches_px[1] * lines_px[1], 0);
    *sink.layout.get() = Layout { width: w, height: h, format, pitches: pitches_px, plane1 };
    1
}

unsafe extern "C" fn cleanup_cb(opaque: *mut c_void) {
    let sink = &*(opaque as *const VideoSink);
    sink.clear();
    (sink.repaint)();
}

unsafe extern "C" fn lock_cb(opaque: *mut c_void, planes: *mut *mut c_void) -> *mut c_void {
    let sink = &*(opaque as *const VideoSink);
    let back = (*sink.back.get()).as_mut_ptr();
    let layout = &*sink.layout.get();
    *planes = back as *mut c_void;
    if layout.format == PixelFormat::P010 {
        *planes.add(1) = back.add(layout.plane1) as *mut c_void;
    }
    std::ptr::null_mut()
}

unsafe extern "C" fn display_cb(opaque: *mut c_void, _picture: *mut c_void) {
    let sink = &*(opaque as *const VideoSink);
    let back = &mut *sink.back.get();
    let layout = &*sink.layout.get();
    let (w, h) = (layout.width, layout.height);
    let spare = &mut *sink.spare.get();
    if layout.format == PixelFormat::Rgba && layout.pitches[0] == w * 4 {
        // VLC asks for a new pointer in lock_cb for each picture. Preserve
        // its padded allocation but only expose the visible rows to GL.
        spare.resize(back.len(), 0);
        std::mem::swap(spare, back);
        spare.truncate(w * h * 4);
    } else if layout.format == PixelFormat::Rgba {
        spare.clear();
        pack(spare, back, layout.pitches[0], w * 4, h);
    } else {
        let (cw, ch) = chroma_size(w, h);
        spare.clear();
        pack(spare, back, layout.pitches[0], w * 2, h);
        pack(spare, &back[layout.plane1..], layout.pitches[1], cw * 4, ch);
    }
    let old = {
        let mut slot = sink.front.lock().unwrap();
        let serial = slot.serial.wrapping_add(1);
        std::mem::replace(&mut *slot, Arc::new(Frame {
            width: w, height: h, format: layout.format, pixels: std::mem::take(spare), serial,
        }))
    };
    if let Ok(mut old) = Arc::try_unwrap(old) {
        // Keep the initialized bytes for a direct buffer swap next frame.
        if layout.format == PixelFormat::Rgba && layout.pitches[0] == w * 4 {
            old.pixels.resize(back.len(), 0);
        }
        *spare = old.pixels;
    }
    (sink.repaint)();
}

fn pack(out: &mut Vec<u8>, plane: &[u8], pitch: usize, width: usize, height: usize) {
    if pitch == width {
        out.extend_from_slice(&plane[..width * height]);
    } else {
        out.reserve(width * height);
        for row in plane.chunks_exact(pitch).take(height) {
            out.extend_from_slice(&row[..width]);
        }
    }
}

/// One eframe-owned native texture, resized in place on format changes.
pub struct SdrTexture {
    texture: eframe::glow::Texture,
    id: egui::TextureId,
    size: (usize, usize),
}

impl SdrTexture {
    pub fn upload(slot: &mut Option<Self>, frame: &mut eframe::Frame, f: &Frame) -> Option<egui::TextureId> {
        use eframe::glow::{self, HasContext as _};
        let gl = frame.gl()?.clone();
        unsafe {
            if slot.is_none() {
                let texture = gl.create_texture().ok()?;
                let id = frame.register_native_glow_texture(texture);
                *slot = Some(Self { texture, id, size: (0, 0) });
            }
            let t = slot.as_mut()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(t.texture));
            let data = glow::PixelUnpackData::Slice(Some(&f.pixels));
            let (w, h) = (f.width as i32, f.height as i32);
            if t.size != (f.width, f.height) {
                for key in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, key, glow::LINEAR as i32);
                }
                for key in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, key, glow::CLAMP_TO_EDGE as i32);
                }
                gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, w, h, 0, glow::RGBA, glow::UNSIGNED_BYTE, data);
                if gl.get_error() != glow::NO_ERROR {
                    gl.bind_texture(glow::TEXTURE_2D, None);
                    return None;
                }
                t.size = (f.width, f.height);
            } else {
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w, h, glow::RGBA, glow::UNSIGNED_BYTE, data);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            Some(t.id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packing_skips_padding_and_preserves_chroma() {
        let mut out = Vec::new();
        pack(&mut out, &[1,2,0,0,3,4,0,0], 4, 2, 2);
        pack(&mut out, &[5,6], 2, 2, 1);
        assert_eq!(out, [1,2,3,4,5,6]);
    }

    #[test]
    fn published_frame_is_stable_across_swaps_and_clear() {
        let sink = VideoSink::new(|| {});
        unsafe {
            *sink.layout.get() = Layout { width: 2, height: 1, format: PixelFormat::Rgba, pitches: [8,0], plane1: 16 };
            *sink.back.get() = vec![1; 16];
            let ptr = &sink as *const _ as *mut c_void;
            display_cb(ptr, std::ptr::null_mut());
            let first = sink.snapshot();
            (*sink.back.get()).fill(2);
            display_cb(ptr, std::ptr::null_mut());
            assert_eq!(sink.snapshot().pixels, vec![2; 8]);
            sink.clear();
            assert_eq!(first.pixels, vec![1; 8]);
            assert_eq!(sink.snapshot().width, 0);
        }
    }
}
