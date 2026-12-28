//! The player window: video surface, controls, playlist and menus.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{
    pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Margin, Rect, RichText, Sense, Stroke,
    TextureHandle, TextureOptions, Ui, UiBuilder,
};

use crate::clip::{self, Marks};
use crate::chat;
use crate::crop::{self, Crop};
use crate::hdr::{self, HdrInfo, Transfer};
use crate::hdr_gl;
use crate::fit;
use crate::info;
use crate::live;
use crate::playlist::{self, Playlist, Repeat};
use crate::sites::{self, Site};
use crate::snapshot::{self, Image};
use crate::store::Store;
use crate::awake::{self, KeepAwake};
use crate::taskbar::{self, ThumbBar};
use crate::theme::{self, Icon};
use crate::twitch;
use crate::video::{PixelFormat, VideoSink};
use crate::vlc::{self, Instance, MediaPlayer};

const SPEEDS: &[f32] = &[0.25, 0.5, 0.75, 1.0, 1.15, 1.25, 1.5, 1.75, 2.0, 3.0];
const HIDE_CONTROLS_AFTER: Duration = Duration::from_millis(2500);
const SAVE_EVERY: Duration = Duration::from_secs(5);
const VOLUME_STEP: i32 = 5;
/// If no 10-bit frame shows up this long after an HDR video started, libVLC
/// could not deliver them; fall back to its own (washed-out) RGBA.
const HDR_FRAME_TIMEOUT: Duration = Duration::from_secs(4);
/// HDR brightness (nits) shown as white at 100 % in the HDR menu. BT.2408's
/// 203 nits came out brighter than other players; this matches PotPlayer.
const HDR_WHITE_NITS: f32 = 290.0;
const HDR_BRIGHTNESS: std::ops::RangeInclusive<i32> = 50..=150;
/// How long to wait for the GPU to hand back an HDR frame being saved.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the info overlay re-reads the bitrate.
const INFO_REFRESH: Duration = Duration::from_secs(1);
/// Holding the mouse button on the video this long plays it at `HOLD_RATE`.
const HOLD_DELAY: f64 = 0.35;
const HOLD_RATE: f32 = 2.0;
/// Moving further than this (points) while holding starts a scrub.
const HOLD_SLOP: f32 = 6.0;
/// Dragging across the whole video width while holding scrubs this far.
const HOLD_SCRUB_MS: i64 = 120_000;
/// How opaque the right-click menu over the video is.
const MENU_OPACITY: f32 = 0.86;
/// How long the clip bar says where a saved clip went.
const CLIP_SAVED_SHOWN: Duration = Duration::from_secs(8);
/// Colour of the clip marks on the seek bar.
/// The "LIVE" mark of a stream being watched as it is broadcast.
const LIVE_COLOR: Color32 = Color32::from_rgb(0xFF, 0x4D, 0x4D);
const CLIP_COLOR: Color32 = Color32::from_rgb(0xFF, 0xC2, 0x3D);
/// How far Shift + drag may move subtitles, as a share of the picture height.
const SUB_LIFT_MAX_UP: f32 = 0.9;
const SUB_LIFT_MAX_DOWN: f32 = 0.2;
/// Smallest window, in points (also set on the viewport in `main`).
pub const MIN_WINDOW: egui::Vec2 = vec2(640.0, 380.0);

/// A frame to save once the HDR renderer has drawn it off screen.
struct PendingCapture {
    since: Instant,
    dir: PathBuf,
    name: String,
}

/// Flags set from libVLC's event thread and consumed on the UI thread.
#[derive(Default)]
struct Events {
    end_reached: AtomicBool,
    error: AtomicBool,
    playing: AtomicBool,
    repaint: Mutex<Option<egui::Context>>,
}

impl Events {
    /// Forgets what the media before reported. libVLC's stop waits for that
    /// media's thread, so nothing of it arrives later: its end or error must
    /// not move on from the next one.
    fn reset(&self) {
        self.end_reached.store(false, Ordering::SeqCst);
        self.error.store(false, Ordering::SeqCst);
        self.playing.store(false, Ordering::SeqCst);
    }
}

unsafe extern "C" fn on_vlc_event(event: *const vlc::libvlc_event_t, data: *mut c_void) {
    let events = &*(data as *const Events);
    match (*event).type_ {
        vlc::EVENT_END_REACHED => events.end_reached.store(true, Ordering::SeqCst),
        vlc::EVENT_ERROR => events.error.store(true, Ordering::SeqCst),
        vlc::EVENT_PLAYING => events.playing.store(true, Ordering::SeqCst),
        _ => {}
    }
    if let Some(ctx) = events.repaint.lock().unwrap().as_ref() {
        ctx.request_repaint();
    }
}

#[derive(PartialEq, Debug)]
enum VideoDrag { Move, Scrub, Ignore }

fn video_drag(windows: bool, primary: bool, secondary: bool, fullscreen: bool, picture: bool) -> VideoDrag {
    if windows && primary {
        if picture && !fullscreen { VideoDrag::Move } else { VideoDrag::Ignore }
    } else if (windows && secondary) || (!windows && primary) {
        VideoDrag::Scrub
    } else {
        VideoDrag::Ignore
    }
}

fn scrub_target(start: i64, dx: f32, width: f32, length: Option<i64>) -> i64 {
    let offset = (dx / width.max(1.0) * HOLD_SCRUB_MS as f32) as i64;
    start.saturating_add(offset).clamp(0, length.unwrap_or(i64::MAX).max(0))
}

pub struct PlayerApp {
    // Field order matters: the player must be dropped before the sink and the
    // event flags it holds raw pointers to.
    player: MediaPlayer,
    instance: Instance,
    sink: Arc<VideoSink>,
    events: Arc<Events>,

    texture: Option<TextureHandle>,
    sdr: Option<crate::video::SdrTexture>,
    direct: Option<egui::TextureId>,
    frame_serial: u64,
    frame_size: (f32, f32),

    /// GPU tone mapper; `None` when the GL context can't run it.
    hdr_gl: Option<hdr_gl::Shared>,
    /// What the current file's metadata says, even if conversion is off.
    hdr: Option<HdrInfo>,
    probing: Option<(String, mpsc::Receiver<Option<HdrInfo>>)>,
    prefetch: Option<std::thread::JoinHandle<()>>,
    /// The current video is requested as P010 and tone-mapped by us.
    hdr_active: bool,
    /// The newest frame is P010 (drawn by `hdr_gl` instead of `texture`).
    hdr_frame: bool,
    /// Set when an HDR video started; cleared by its first P010 frame.
    hdr_wait: Option<Instant>,
    /// Location for which libVLC failed to deliver P010 frames.
    hdr_failed: Option<String>,

    playlist: Playlist,
    show_playlist: bool,
    selected: Option<usize>,

    volume: i32,
    muted: bool,
    rate: f32,
    crop: Crop,
    subtitle_delay_ms: i64,
    audio_delay_ms: i64,
    /// Subtitle text size, percent.
    subtitle_scale: i32,
    /// How far subtitles are lifted above their usual place, as a share of
    /// the picture height (so it suits any resolution).
    subtitle_lift: f32,
    /// `sub-margin` last given to libVLC, in video pixels.
    subtitle_margin_px: Option<i32>,
    /// Shift + drag on the video: (lift at the press, pointer y at the press).
    subtitle_drag: Option<(f32, f32)>,

    seek_drag: Option<f32>,
    fullscreen: bool,
    last_activity: Instant,
    url_dialog: Option<String>,
    /// Subtitle files to attach once the current media is actually playing.
    pending_subtitles: Vec<PathBuf>,
    status: Option<(String, Instant)>,

    store: Store,
    /// Saved position to jump to once the new media starts playing.
    resume_at: Option<i64>,
    /// Don't announce the resume (the video was restarted on purpose).
    resume_quietly: bool,
    last_save: Instant,
    /// Unused fraction of mouse-wheel notches (touchpads scroll in pixels).
    wheel_acc: f32,
    icon: Option<TextureHandle>,
    thumb_bar: ThumbBar,
    /// Keeps the screen on while a video plays.
    keep_awake: KeepAwake,

    capture: Option<PendingCapture>,
    /// Results of saving frames, from the background writer.
    saved_tx: mpsc::Sender<Result<PathBuf, String>>,
    saved_rx: mpsc::Receiver<Result<PathBuf, String>>,
    last_saved: Option<PathBuf>,

    /// The Tab overlay with codecs and bitrate.
    show_info: bool,
    info: Option<(vlc::MediaInfo, Instant)>,
    /// Tab was pressed (taken out of egui's input, where it moves focus).
    tab_pressed: bool,
    /// Size the window to the next video frame.
    fit_pending: bool,
    /// Picture size (points) to keep when the window is refitted after the
    /// playlist was shown or hidden; `None` fits the video at its own size.
    fit_keep: Option<egui::Vec2>,
    /// Where the video was drawn last frame.
    video_rect: Rect,
    window_title: String,
    /// Playing at `HOLD_RATE` while the mouse button is held on the video.
    boosting: bool,
    /// The current press on the video turned into a hold-scrub: (the media
    /// time where the press started, pointer x there, last applied time).
    hold_scrub: Option<(i64, f32, i64)>,
    /// The current press on the video was spent with nothing to do.
    hold_dragged: bool,

    /// The piece of the current video marked for saving as a clip.
    clip: Option<Marks>,
    /// The marked piece is being played once to check it; true once the
    /// player has got to it (a seek takes a moment to show in its time).
    clip_preview: Option<bool>,
    /// The clip being written.
    clip_export: Option<clip::Export>,
    last_clip: Option<PathBuf>,
    /// When the last clip was saved, to say so in the clip bar for a while.
    clip_saved: Option<Instant>,

    /// Whether the current media is a live stream, and where in it we are.
    live: live::Detector,
    /// The clock the live stream's time is compared with.
    clock: Instant,
    /// A page of a site (Twitch, YouTube) is about to play: its location in
    /// the playlist, the site's name, and where its stream arrives from the
    /// thread asking the site.
    resolving: Option<(String, &'static str, mpsc::Receiver<Result<sites::Stream, String>>)>,
    /// The chat of the Twitch channel being played, unless it is turned off.
    pub(crate) chat: Option<chat::Chat>,
    pub(crate) chat_log: chat::Log,
    /// The chat has the playlist's place this frame (otherwise it is drawn
    /// over the video).
    chat_in_panel: bool,
}

impl PlayerApp {
    pub fn new(cc: &eframe::CreationContext<'_>, files: Vec<PathBuf>) -> Result<Self, String> {
        crate::startup::stage("Loading interface and preferences");
        theme::apply(&cc.egui_ctx);
        let store = Store::load();
        let icon = eframe::icon_data::from_png_bytes(crate::ICON_PNG).ok().map(|i| {
            let img = egui::ColorImage::from_rgba_unmultiplied([i.width as usize, i.height as usize], &i.rgba);
            let opts = TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
            cc.egui_ctx.load_texture("app_icon", img, opts)
        });

        crate::startup::stage("Initializing HDR shaders");
        let hdr_gl = cc.gl.as_ref().and_then(|gl| hdr_gl::Renderer::new(gl)).map(|r| Arc::new(Mutex::new(r)));

        // libVLC does not look at the system's proxy itself.
        crate::startup::stage("Loading proxy settings");
        crate::proxy::configure(store.proxy.as_deref());
        let proxy = crate::proxy::for_url("https://www.youtube.com/").map(|p| format!("--http-proxy={}", p.url()));
        // RESUMO_VLC_LOG=<file> has libVLC write down what it does, to find
        // out why something does not play.
        let log = std::env::var("RESUMO_VLC_LOG").ok().filter(|f| !f.is_empty());
        // libVLC gives a connection 5 seconds to be set up, which a chain of
        // proxies does not always manage.
        let mut args = vec!["--no-video-title-show", "--ipv4-timeout=20000", if log.is_some() { "--verbose=2" } else { "--quiet" }];
        args.extend(proxy.as_deref());
        crate::startup::stage("Initializing libVLC");
        let instance = Instance::new(&args)?;
        if let Some(file) = &log {
            let route = match &proxy {
                Some(_) => format!("Resumo Beta: libVLC goes through the proxy {}", crate::proxy::for_url("https://www.youtube.com/").map(|p| p.address).unwrap_or_default()),
                None => "Resumo Beta: no proxy found, libVLC connects directly".to_owned(),
            };
            let _ = instance.log_to(file, &route);
        }
        crate::startup::stage("Creating media player");
        let player = MediaPlayer::new(&instance)?;

        let ctx = cc.egui_ctx.clone();
        let sink = Arc::new(VideoSink::new(move || ctx.request_repaint()));
        let events = Arc::new(Events::default());
        *events.repaint.lock().unwrap() = Some(cc.egui_ctx.clone());
        sink.set_player(player.handle());
        unsafe {
            player.set_video_callbacks(&sink.callbacks());
            player.attach_events(
                &[vlc::EVENT_END_REACHED, vlc::EVENT_ERROR, vlc::EVENT_PLAYING],
                on_vlc_event,
                Arc::as_ptr(&events) as *mut c_void,
            );
        }

        let (saved_tx, saved_rx) = mpsc::channel();
        let mut app = Self {
            player,
            instance,
            sink,
            events,
            texture: None,
            sdr: None,
            direct: None,
            frame_serial: 0,
            frame_size: (0.0, 0.0),
            hdr_gl,
            hdr: None,
            probing: None,
            prefetch: None,
            hdr_active: false,
            hdr_frame: false,
            hdr_wait: None,
            hdr_failed: None,
            playlist: Playlist::default(),
            // Opened with a file (e.g. from Explorer): go straight to the video.
            show_playlist: files.is_empty(),
            selected: None,
            volume: store.volume.unwrap_or(80).clamp(0, 150),
            muted: false,
            rate: 1.0,
            crop: Crop::None,
            subtitle_delay_ms: 0,
            audio_delay_ms: 0,
            subtitle_scale: store.subtitle_scale.unwrap_or(100),
            subtitle_lift: store.subtitle_lift.unwrap_or(0.0),
            subtitle_margin_px: None,
            subtitle_drag: None,
            seek_drag: None,
            fullscreen: false,
            last_activity: Instant::now(),
            url_dialog: None,
            pending_subtitles: Vec::new(),
            status: None,
            store,
            resume_at: None,
            resume_quietly: false,
            last_save: Instant::now(),
            wheel_acc: 0.0,
            icon,
            thumb_bar: ThumbBar::default(),
            keep_awake: KeepAwake::default(),
            capture: None,
            saved_tx,
            saved_rx,
            last_saved: None,
            show_info: false,
            info: None,
            tab_pressed: false,
            fit_pending: false,
            fit_keep: None,
            video_rect: Rect::NOTHING,
            window_title: String::new(),
            boosting: false,
            hold_scrub: None,
            hold_dragged: false,
            clip: None,
            clip_preview: None,
            clip_export: None,
            last_clip: None,
            clip_saved: None,
            live: live::Detector::default(),
            clock: Instant::now(),
            resolving: None,
            chat: None,
            chat_log: chat::Log::default(),
            chat_in_panel: false,
        };
        crate::startup::stage("Configuring subtitles");
        app.player.set_subtitle_scale(app.subtitle_scale);
        crate::startup::stage("Opening startup items");
        app.add_paths(files, true);
        Ok(app)
    }

    // ---------------------------------------------------------------- playback

    fn play_index(&mut self, index: usize) {
        self.playlist.reset_failures();
        self.try_index(index);
    }

    fn try_index(&mut self, index: usize) {
        let Some(item) = self.playlist.items.get(index) else { return };
        let location = item.location.clone();
        self.remember_position();
        self.player.stop();
        self.events.reset();
        self.sink.clear();
        self.playlist.current = Some(index);
        self.selected = Some(index);
        self.subtitle_delay_ms = 0;
        self.audio_delay_ms = 0;
        self.subtitle_margin_px = None;
        self.subtitle_drag = None;
        self.seek_drag = None;
        self.pending_subtitles.clear();
        self.resume_at = None;
        self.resume_quietly = false;
        self.info = None;
        self.fit_pending = true;
        self.fit_keep = None;
        self.clip = None;
        self.clip_preview = None;
        self.hdr = None;
        self.hdr_active = false;
        self.hdr_wait = None;
        self.resolving = None;
        self.probing = None;

        // A page of Twitch or YouTube is not a stream: ask the site where
        // the stream is first, without holding up the window meanwhile.
        if let Some(site) = Site::of(&location) {
            self.live = live::Detector::new(site.always_live());
            let (tx, rx) = mpsc::channel();
            let ctx = self.events.repaint.lock().unwrap().clone();
            let name = site.name();
            std::thread::spawn(move || {
                let _ = tx.send(site.resolve());
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
            self.resolving = Some((location, name, rx));
            return;
        }
        self.live = live::Detector::new(false);
        if !location.contains("://") {
            let (tx, rx) = mpsc::channel();
            let file = PathBuf::from(&location);
            let ctx = self.events.repaint.lock().unwrap().clone();
            if std::thread::Builder::new().name("hdr-probe".into()).spawn(move || {
                let _ = tx.send(hdr::cached(&file));
                if let Some(ctx) = ctx { ctx.request_repaint(); }
            }).is_ok() {
                self.probing = Some((location, rx));
                return;
            }
            self.hdr = hdr::probe(Path::new(&location));
        }
        self.start_media(&location, &location, None);
    }

    /// Plays `address` as the playlist's `location` (they differ for a page
    /// of Twitch or YouTube), with the sound from `audio` if it comes apart.
    /// The player is stopped and the state reset by `play_index`.
    fn start_media(&mut self, location: &str, address: &str, audio: Option<&str>) {
        self.hdr_active = self.hdr.is_some()
            && self.hdr_gl.is_some()
            && !self.store.hdr_off
            && self.hdr_failed.as_deref() != Some(location);
        self.sink.set_format(if self.hdr_active { PixelFormat::P010 } else { PixelFormat::Rgba });
        // libVLC plays a second address alongside as the media's "slave".
        let options: Vec<String> = audio.map(|a| format!(":input-slave={a}")).into_iter().collect();
        if let Err(e) = self.player.set_media_with(address, &options) {
            self.playlist.current = None;
            self.notify(format!("Не удалось открыть: {e}"));
            return;
        }
        // A live stream has nowhere to continue from.
        if !self.resume_quietly {
            self.resume_at = if self.live.expects_live() { None } else { self.store.position(location) };
        }
        if !self.player.play() {
            self.notify("Не удалось начать воспроизведение");
        }
    }

    /// Takes a site's answer about the stream, once it is there.
    fn poll_resolving(&mut self) {
        if let Some((location, rx)) = self.probing.take() {
            if !self.playlist.current.and_then(|i| self.playlist.items.get(i)).is_some_and(|it| it.location == location) {
                return;
            }
            self.hdr = match rx.try_recv() {
                Ok(info) => info,
                Err(mpsc::TryRecvError::Empty) => {
                    self.probing = Some((location, rx));
                    return;
                }
                Err(_) => None,
            };
            self.start_media(&location, &location, None);
            return;
        }
        let Some((location, site, rx)) = self.resolving.take() else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                self.resolving = Some((location, site, rx));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("не удалось получить поток".to_owned()),
        };
        // The playlist may have changed while the site was answering.
        let Some(index) = self.playlist.current.filter(|&i| self.playlist.items.get(i).is_some_and(|it| it.location == location))
        else {
            return;
        };
        match result {
            Ok(stream) => {
                if let (Some(title), Some(item)) = (&stream.title, self.playlist.items.get_mut(index)) {
                    item.title = title.clone();
                }
                // Only now is it known whether a YouTube link is a broadcast.
                self.live = live::Detector::new(stream.live || self.live.expects_live());
                // A broadcast's playlist libVLC fetches through the proxy itself.
                let behind = |address: &str| if stream.live { address.to_owned() } else { crate::relay::through(address) };
                let (address, audio) = (behind(&stream.address), stream.audio.as_deref().map(behind));
                self.start_media(&location, &address, audio.as_deref());
            }
            Err(e) => {
                let name = self.current_title().unwrap_or_default();
                self.stop();
                self.notify(format!("{site}, {name}: {e}"));
            }
        }
    }

    /// The current media is a live stream (or is going to be one).
    fn is_live(&self) -> bool {
        self.live.expects_live() || self.live.live().is_some()
    }

    /// Looks whether the current media turned out to be a live stream.
    fn poll_live(&mut self) {
        if !self.is_active() || self.resolving.is_some() || !self.player.is_playing() {
            return;
        }
        let Some(location) = self.playlist.current.and_then(|i| self.playlist.items.get(i)).map(|it| it.location.clone()) else { return };
        let was_live = self.live.live().is_some();
        let network = location.contains("://") && !location.starts_with("file://");
        self.live.update(network, self.clock.elapsed().as_millis() as i64, self.player.time(), self.player.length());
        if !was_live && self.live.live().is_some() {
            // What was taken for a video's length and position meant nothing.
            self.store.forget(&location);
            if let Some(item) = self.playlist.current.and_then(|i| self.playlist.items.get_mut(i)) {
                item.duration = None;
            }
            self.clip = None;
            self.clip_preview = None;
        }
    }

    /// Moves within a live stream to where `target` says, if it says so.
    fn seek_live(&mut self, target: impl FnOnce(&mut live::Live, i64) -> Option<f32>) {
        let clock = self.clock.elapsed().as_millis() as i64;
        if let Some(position) = self.live.live_mut().and_then(|live| target(live, clock)) {
            self.player.set_position(position);
        }
    }

    /// Starts the current video again where it is (after an HDR mode change).
    fn reload_current(&mut self) {
        let Some(i) = self.playlist.current else { return };
        let t = self.player.time();
        let clip = self.clip;
        self.play_index(i);
        // Same video: keep the window and the clip marks as the user left them.
        self.fit_pending = false;
        self.clip = clip;
        if t > 0 {
            self.resume_at = Some(t);
            self.resume_quietly = true;
        }
    }

    fn set_hdr_conversion(&mut self, on: bool) {
        if self.store.hdr_off == !on {
            return;
        }
        self.store.set_hdr_off(!on);
        self.store.save();
        self.hdr_failed = None;
        self.notify(if on { "Преобразование HDR: включено" } else { "Преобразование HDR: выключено" });
        if self.hdr.is_some() {
            self.reload_current();
        }
    }

    /// Nits shown as white, from the brightness setting.
    fn hdr_white(&self) -> f32 {
        HDR_WHITE_NITS * 100.0 / self.store.hdr_brightness.unwrap_or(100) as f32
    }

    fn is_active(&self) -> bool {
        self.playlist.current.is_some()
    }

    /// Saves the frame on screen (cropped as shown, at the video's own
    /// resolution) as a PNG in Pictures/Resumo.
    fn save_frame(&mut self, ctx: &egui::Context) {
        if !self.has_picture() {
            self.notify("Нет кадра для сохранения");
            return;
        }
        let dir = snapshot::folder();
        let name = snapshot::file_name(&self.current_title().unwrap_or_default(), self.player.time());
        if self.hdr_frame {
            // Only the GPU has the converted picture; it reads it back while painting.
            if let Some(r) = &self.hdr_gl {
                r.lock().unwrap().capture = true;
                self.capture = Some(PendingCapture { since: Instant::now(), dir, name });
                ctx.request_repaint();
            }
            return;
        }
        let (w, h) = self.frame_size;
        let uv = self.crop.uv_rect(w, h);
        let image = self.sink.with_frame(|f| {
            (f.width > 0 && f.format == PixelFormat::Rgba)
                .then(|| Image { width: f.width, height: f.height, rgba: f.pixels.clone() })
        });
        match image {
            Some(img) => self.write_frame(ctx, img.crop(uv), dir, name),
            None => self.notify("Нет кадра для сохранения"),
        }
    }

    fn write_frame(&self, ctx: &egui::Context, image: Image, dir: PathBuf, name: String) {
        let tx = self.saved_tx.clone();
        let ctx = ctx.clone();
        // PNG encoding of a 4K frame takes a moment; keep the UI responsive.
        std::thread::spawn(move || {
            let result = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|()| {
                let path = snapshot::unique_path(&dir, &name);
                image.save_png(&path).map(|()| path)
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    fn poll_saved_frames(&mut self, ctx: &egui::Context) {
        if let Some(pending) = &self.capture {
            let got = self.hdr_gl.as_ref().and_then(|r| r.lock().unwrap().captured.take());
            match got {
                Some(Some(image)) => {
                    let pending = self.capture.take().unwrap();
                    self.write_frame(ctx, image, pending.dir, pending.name);
                }
                Some(None) => {
                    self.capture = None;
                    self.notify("Не удалось сохранить кадр");
                }
                None if pending.since.elapsed() >= CAPTURE_TIMEOUT => {
                    self.capture = None;
                    if let Some(r) = &self.hdr_gl {
                        r.lock().unwrap().capture = false;
                    }
                    self.notify("Не удалось сохранить кадр");
                }
                None => ctx.request_repaint(),
            }
        }
        while let Ok(result) = self.saved_rx.try_recv() {
            match result {
                Ok(path) => {
                    self.notify(format!("Кадр сохранён в {}", short_folder(&path).display()));
                    self.last_saved = Some(path);
                }
                Err(e) => self.notify(format!("Не удалось сохранить кадр: {e}")),
            }
        }
    }

    fn open_frames_folder(&mut self) {
        match &self.last_saved {
            Some(path) if path.exists() => snapshot::reveal(path),
            _ => {
                let dir = snapshot::folder();
                let _ = std::fs::create_dir_all(&dir);
                snapshot::reveal(&dir);
            }
        }
    }

    fn has_picture(&self) -> bool {
        self.direct.is_some() || self.texture.is_some() || self.hdr_frame
    }

    fn toggle_pause(&mut self) {
        if !self.is_active() {
            if let Some(i) = self.selected.or(self.playlist.next_index(false)) {
                self.play_index(i);
            }
            return;
        }
        if self.resolving.is_some() || self.probing.is_some() {
            return;
        }
        let playing = self.player.is_playing();
        self.player.set_pause(playing);
        self.clip_preview = None;

        // Pausing ends a clip that has no end yet.
        if let (true, Some(marks)) = (playing, &mut self.clip) {
            if marks.end.is_none() {
                marks.set_end(self.player.time());
            }
        }
    }

    fn stop(&mut self) {
        self.remember_position();
        self.store.save();
        self.player.stop();
        self.events.reset();
        self.sink.clear();
        self.playlist.current = None;
        self.clip = None;
        self.clip_preview = None;
        self.resolving = None;
        self.probing = None;
        self.live = live::Detector::default();
    }

    // ------------------------------------------------------------------ clips

    /// Starts a clip at the current position, or moves the start of the one
    /// being marked.
    fn mark_clip_start(&mut self) {
        if self.is_live() {
            self.notify("Из прямого эфира клип вырезать нельзя");
            return;
        }
        // The clip is cut from the file itself, and a site's page is not one.
        let location = self.playlist.current.and_then(|i| self.playlist.items.get(i)).map(|it| it.location.as_str());
        if let Some(site) = location.and_then(Site::of) {
            self.notify(format!("Из видео {} клип вырезать нельзя", site.name()));
            return;
        }
        if !self.is_active() || !self.player.is_seekable() || self.player.length().is_none() {
            self.notify("Клип можно вырезать только из видео с перемоткой");
            return;
        }
        let t = self.player.time();
        self.clip_preview = None;
        self.clip_saved = None;
        match &mut self.clip {
            Some(marks) => marks.set_start(t),
            None => self.clip = Some(Marks::new(t)),
        }
        let hint = if self.player.is_playing() { "поставьте на паузу в конце" } else { "включите и поставьте на паузу в конце" };
        self.notify(format!("Начало клипа: {}, {hint}", format_time(t)));
    }

    fn mark_clip_end(&mut self) {
        let t = self.player.time();
        let Some(marks) = &mut self.clip else {
            self.notify("Сначала отметьте начало клипа (I)");
            return;
        };
        self.clip_preview = None;
        if marks.set_end(t) {
            self.notify(format!("Конец клипа: {}", format_time(t)));
        } else {
            self.notify("Конец клипа должен быть после начала");
        }
    }

    fn cancel_clip(&mut self) {
        self.clip = None;
        self.clip_preview = None;
        self.clip_export = None;
    }

    /// Plays the marked piece once and pauses at its end.
    fn preview_clip(&mut self) {
        let Some((start, _)) = self.clip.and_then(|m| m.range(self.player.time())) else { return };
        // The end no longer follows the video once it jumps back to the start.
        if let Some(marks) = &mut self.clip {
            marks.set_end(self.player.time());
        }
        self.player.set_time(start);
        self.player.set_pause(false);
        self.clip_preview = Some(false);
    }

    /// Writes the marked piece into `Videos/Resumo`, in the background.
    fn save_clip(&mut self) {
        let now = self.player.time();
        let Some((start, end)) = self.clip.and_then(|m| m.range(now)) else {
            self.notify("Отметьте конец клипа: поставьте на паузу или нажмите O");
            return;
        };
        let Some(item) = self.playlist.current.and_then(|i| self.playlist.items.get(i)) else { return };
        if self.player.is_playing() {
            self.player.set_pause(true);
        }
        self.clip_preview = None;
        self.clip = Some(Marks { start, end: Some(end) });
        let info = self.player.media_info();
        let job = clip::Job {
            source: item.location.clone(),
            mp4_source: clip::is_mp4(&item.location),
            start,
            end,
            audio_track: self.player.audio_track(),
            dir: clip::folder(),
            stem: clip::file_stem(&item.title, start, end),
            containers: clip::containers(
                info.video.as_ref().map(|v| v.fourcc.as_str()),
                info.audio.as_ref().map(|a| a.fourcc.as_str()),
            ),
        };
        match clip::Export::start(&self.instance, job) {
            Ok(export) => self.clip_export = Some(export),
            Err(e) => self.notify(format!("Не удалось сохранить клип: {e}")),
        }
    }

    fn poll_clip(&mut self, ctx: &egui::Context) {
        if let Some(seen) = self.clip_preview {
            let now = self.player.time();
            match self.clip.and_then(|m| m.end.map(|end| (m.start, end))) {
                Some((start, end)) if seen && now >= end => {
                    self.player.set_pause(true);
                    self.clip_preview = None;
                    self.notify(format!("Клип: {} – {}", format_time(start), format_time(end)));
                }
                Some((_, end)) => self.clip_preview = Some(seen || now < end),
                None => self.clip_preview = None,
            }
            ctx.request_repaint_after(Duration::from_millis(30));
        }
        let Some(export) = &mut self.clip_export else { return };
        match export.poll(&self.instance) {
            clip::Status::Running => ctx.request_repaint_after(Duration::from_millis(100)),
            clip::Status::Done(path) => {
                self.clip_export = None;
                self.clip = None;
                self.last_clip = Some(path);
                self.clip_saved = Some(Instant::now());
            }
            clip::Status::Failed(e) => {
                self.clip_export = None;
                self.notify(format!("Не удалось сохранить клип: {e}"));
            }
        }
    }

    fn open_clips_folder(&mut self) {
        match &self.last_clip {
            Some(path) if path.exists() => snapshot::reveal(path),
            _ => {
                let dir = clip::folder();
                let _ = std::fs::create_dir_all(&dir);
                snapshot::reveal(&dir);
            }
        }
    }

    /// The clip bar above the controls: the marked piece, buttons to adjust,
    /// check and save it, and the progress while it is written.
    fn clip_panel(&mut self, ui: &mut Ui, ctx: &egui::Context, rect: Rect) {
        let row = Rect::from_min_max(
            pos2(rect.left() + 14.0, rect.bottom() - 78.0 - 44.0),
            pos2(rect.right() - 14.0, rect.bottom() - 78.0 - 6.0),
        );
        // Darker than the control capsules: it lies over subtitles.
        let frame = egui::Frame::new()
            .fill(Color32::from_black_alpha(215))
            .corner_radius(CornerRadius::same(19))
            .inner_margin(Margin::same(4));
        let flat = |text: &str| egui::Button::new(RichText::new(text).color(theme::TEXT)).frame_when_inactive(false);
        let Some(marks) = self.clip else {
            // Nothing is being marked: say where the last clip went, for a while.
            let Some(path) = self.last_clip.clone().filter(|_| self.clip_saved.is_some_and(|t| t.elapsed() < CLIP_SAVED_SHOWN))
            else {
                self.clip_saved = None;
                return;
            };
            ctx.request_repaint_after(Duration::from_millis(500));
            ui.scope_builder(UiBuilder::new().max_rect(row).layout(Layout::left_to_right(Align::Center)), |ui| {
                frame.show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.set_min_height(30.0);
                    ui.add_space(10.0);
                    ui.label(RichText::new("Клип сохранён").strong().color(CLIP_COLOR));
                    ui.label(RichText::new(format!("в {}", short_folder(&path).display())).color(theme::TEXT));
                    if ui.add(flat("Показать в папке")).clicked() {
                        snapshot::reveal(&path);
                        self.clip_saved = None;
                    }
                    if theme::icon_button(ui, Icon::Close, "Закрыть", false).clicked() {
                        self.clip_saved = None;
                    }
                });
            });
            return;
        };
        let now = self.player.time();
        let range = marks.range(now);
        let mut action = None;
        ui.scope_builder(UiBuilder::new().max_rect(row).layout(Layout::left_to_right(Align::Center)), |ui| {
            frame.show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.set_min_height(30.0);
                ui.add_space(10.0);
                ui.label(RichText::new("Клип").strong().color(CLIP_COLOR));
                let times = match range {
                    Some((start, end)) => {
                        format!("{} – {}, {}", format_time(start), format_time(end), format_length(end - start))
                    }
                    None => format!("{} – …", format_time(marks.start)),
                };
                ui.label(RichText::new(times).color(theme::TEXT));
                if let Some(export) = &self.clip_export {
                    ui.add(egui::Spinner::new().size(14.0));
                    let percent = (export.progress() * 100.0).round();
                    ui.label(RichText::new(format!("Сохраняю… {percent} %")).color(theme::TEXT_DIM));
                    if ui.button("Отмена").clicked() {
                        action = Some(ClipAction::Cancel);
                    }
                    ui.add_space(4.0);
                    return;
                }
                if marks.end.is_none() {
                    let hint = if self.player.is_playing() { "пауза в конце клипа" } else { "включите видео" };
                    ui.label(RichText::new(hint).color(theme::TEXT_DIM));
                }
                if ui.add(flat("Начало")).on_hover_text("Начать клип с этого места (I)").clicked() {
                    action = Some(ClipAction::Start);
                }
                if ui.add(flat("Конец")).on_hover_text("Закончить клип на этом месте (O)").clicked() {
                    action = Some(ClipAction::End);
                }
                if ui
                    .add_enabled(range.is_some(), flat("Просмотр"))
                    .on_hover_text("Проиграть клип от начала до конца")
                    .clicked()
                {
                    action = Some(ClipAction::Preview);
                }
                if ui
                    .add_enabled_ui(range.is_some(), |ui| theme::pill(ui, None, "Сохранить"))
                    .inner
                    .on_hover_text("Сохранить клип в папку «Видео\\Resumo» без перекодирования")
                    .clicked()
                {
                    action = Some(ClipAction::Save);
                }
                if theme::icon_button(ui, Icon::Close, "Отменить клип (Esc)", false).clicked() {
                    action = Some(ClipAction::Cancel);
                }
            });
        });
        match action {
            Some(ClipAction::Start) => self.mark_clip_start(),
            Some(ClipAction::End) => self.mark_clip_end(),
            Some(ClipAction::Preview) => self.preview_clip(),
            Some(ClipAction::Save) => self.save_clip(),
            Some(ClipAction::Cancel) => self.cancel_clip(),
            None => {}
        }
    }

    fn next(&mut self, auto: bool) {
        match self.playlist.next_index(auto) {
            Some(i) => self.play_index(i),
            None => self.stop(),
        }
    }

    fn prev(&mut self) {
        // Like most players: restart the track unless we are near its start.
        if self.is_active() && !self.is_live() && self.player.time() > 3000 {
            self.player.set_time(0);
        } else if let Some(i) = self.playlist.prev_index() {
            self.play_index(i);
        }
    }

    fn seek_by(&mut self, delta_ms: i64) {
        if self.is_live() {
            self.seek_live(|live, clock| live.seek_by(delta_ms, clock));
            match self.live.live() {
                Some(live) if !live.can_rewind() => self.notify("Этот эфир нельзя перематывать"),
                Some(live) if live.is_at_edge() => self.notify("Прямой эфир"),
                Some(live) => self.notify(format!("Эфир: {}", live::format_behind(live.behind()))),
                None => {}
            }
            return;
        }
        if self.is_active() && self.player.is_seekable() {
            let t = self.player.time() + delta_ms;
            let t = self.player.length().map_or(t, |l| t.min(l - 500)).max(0);
            self.player.set_time(t);
        }
    }

    /// Saves where the current video is, so it can continue from there later.
    fn remember_position(&mut self) {
        if self.probing.is_some() || self.resolving.is_some() { return; }
        let Some(item) = self.playlist.current.and_then(|i| self.playlist.items.get(i)) else { return };
        // Live streams have no length and cannot be resumed.
        if self.is_live() {
            return;
        }
        if let (Some(len), true) = (self.player.length(), self.player.is_seekable()) {
            self.store.set_position(&item.location, self.player.time(), Some(len));
        }
    }

    fn set_audio_device(&mut self, device: &vlc::AudioDevice) {
        self.player.set_audio_device(&device.id);
        self.store.set_audio_device(Some(device.id.clone()));
        self.store.save();
        self.notify(format!("Звук: {}", device.name));
    }

    fn set_volume(&mut self, v: i32) {
        self.volume = v.clamp(0, 150);
        self.player.set_volume(self.volume);
        self.store.set_volume(self.volume);
        if self.muted {
            self.muted = false;
            self.player.set_mute(false);
        }
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        self.player.set_mute(self.muted);
    }

    fn set_crop(&mut self, crop: Crop) {
        self.crop = crop;
        self.notify(format!("Кадрирование: {}", crop.label()));
    }

    fn cycle_crop(&mut self) {
        let modes: Vec<Crop> = std::iter::once(Crop::None).chain(crop::PRESETS.iter().map(|(_, c)| *c)).collect();
        let i = modes.iter().position(|c| *c == self.crop).map_or(0, |i| (i + 1) % modes.len());
        self.set_crop(modes[i]);
    }

    fn cycle_audio(&mut self) {
        let tracks: Vec<_> = self.player.audio_tracks().into_iter().filter(|t| t.id >= 0).collect();
        if tracks.is_empty() {
            return;
        }
        let cur = self.player.audio_track();
        let i = tracks.iter().position(|t| t.id == cur).map_or(0, |i| (i + 1) % tracks.len());
        self.player.set_audio_track(tracks[i].id);
        self.notify(format!("Аудио: {}", tracks[i].name));
    }

    fn cycle_subtitles(&mut self) {
        let tracks = self.player.subtitle_tracks();
        if tracks.is_empty() {
            self.notify("Субтитров нет");
            return;
        }
        let cur = self.player.subtitle_track();
        let i = tracks.iter().position(|t| t.id == cur).map_or(0, |i| (i + 1) % tracks.len());
        self.player.set_subtitle_track(tracks[i].id);
        self.notify(format!("Субтитры: {}", track_name(&tracks[i])));
    }

    fn notify(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), Instant::now()));
    }

    // ------------------------------------------------------------ open & add

    fn add_paths(&mut self, paths: Vec<PathBuf>, play: bool) {
        // Subtitle files go to the current video, everything else to the playlist.
        let cwd = std::env::current_dir().unwrap_or_default();
        let (subs, media): (Vec<_>, Vec<_>) =
            paths.into_iter().map(|p| cwd.join(p)).partition(|p| playlist::has_extension(p, playlist::SUBTITLE_EXTENSIONS));
        let first_new = self.playlist.items.len();
        let added: usize = media.iter().map(|p| self.playlist.add_path(p)).sum();
        if added > 0 && (play || !self.is_active()) {
            self.play_index(first_new);
        }
        for s in subs {
            if self.is_active() && self.player.is_playing() {
                self.load_subtitle(&s);
            } else if self.is_active() {
                self.pending_subtitles.push(s);
            }
        }
    }

    fn load_subtitle(&mut self, path: &std::path::Path) {
        if self.player.add_subtitle_file(&vlc::path_to_uri(path)) {
            self.notify(format!("Субтитры загружены: {}", path.file_name().unwrap_or_default().to_string_lossy()));
        } else {
            self.notify("Не удалось загрузить субтитры");
        }
    }

    fn open_files_dialog(&mut self, play: bool) {
        let files = rfd::FileDialog::new()
            .set_title("Открыть медиафайлы")
            .add_filter("Видео и аудио", playlist::MEDIA_EXTENSIONS)
            .add_filter("Плейлист", playlist::PLAYLIST_EXTENSIONS)
            .add_filter("Все файлы", &["*"])
            .pick_files();
        if let Some(files) = files {
            self.add_paths(files, play);
        }
    }

    fn open_folder_dialog(&mut self) {
        if let Some(dir) = rfd::FileDialog::new().set_title("Добавить папку").pick_folder() {
            self.add_paths(vec![dir], false);
        }
    }

    fn open_subtitle_dialog(&mut self) {
        let file = rfd::FileDialog::new()
            .set_title("Загрузить субтитры")
            .add_filter("Субтитры", playlist::SUBTITLE_EXTENSIONS)
            .pick_file();
        if let Some(f) = file {
            self.load_subtitle(&f);
        }
    }

    fn save_playlist_dialog(&mut self) {
        let file = rfd::FileDialog::new()
            .set_title("Сохранить плейлист")
            .add_filter("M3U", &["m3u"])
            .set_file_name("playlist.m3u")
            .save_file();
        if let Some(f) = file {
            match self.playlist.save_m3u(&f) {
                Ok(()) => self.notify("Плейлист сохранён"),
                Err(e) => self.notify(format!("Ошибка сохранения: {e}")),
            }
        }
    }

    // ------------------------------------------------------------ per frame

    fn poll(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.poll_resolving();
        self.poll_chat();
        if self.events.playing.swap(false, Ordering::SeqCst) {
            if !self.playlist.shuffle && self.playlist.repeat != Repeat::One &&
                self.prefetch.as_ref().is_none_or(|t| t.is_finished()) {
                if let Some(item) = self.playlist.current.and_then(|i| self.playlist.items.get(i + 1))
                    .filter(|it| !it.location.contains("://") && !it.location.starts_with("\\\\")) {
                    let path = PathBuf::from(&item.location);
                    self.prefetch = std::thread::Builder::new().name("hdr-next".into()).spawn(move || {
                        let _ = hdr::cached(&path);
                    }).ok();
                }
            }
            // The audio output exists only once playback started.
            self.player.set_volume(self.volume);
            self.player.set_mute(self.muted);
            self.player.set_rate(self.rate);
            if let Some(dev) = self.store.audio_device.clone() {
                self.player.set_audio_device(&dev);
            }
            for s in std::mem::take(&mut self.pending_subtitles) {
                self.load_subtitle(&s);
            }
            if let Some(ms) = self.resume_at.take() {
                if self.player.is_seekable() && self.player.length().is_none_or(|l| ms < l) {
                    self.player.set_time(ms);
                    if !self.resume_quietly {
                        self.notify(format!("Продолжаю с {}", format_time(ms)));
                    }
                }
            }
            if self.hdr_active && !self.hdr_frame {
                self.hdr_wait = Some(Instant::now());
            }
            if let (Some(i), Some(len), false) = (self.playlist.current, self.player.length(), self.is_live()) {
                if let Some(item) = self.playlist.items.get_mut(i) {
                    item.duration = Some(len);
                }
            }
        }
        self.poll_live();
        if self.events.error.swap(false, Ordering::SeqCst) {
            let name = self.current_title().unwrap_or_default();
            self.notify(format!("Ошибка воспроизведения: {name}"));
            self.events.end_reached.store(false, Ordering::SeqCst);
            match self.playlist.after_error() {
                Some(i) => self.try_index(i),
                None => self.stop(),
            }
        } else if self.events.end_reached.swap(false, Ordering::SeqCst) {
            // Watched to the end: next time start from the beginning.
            if let Some(item) = self.playlist.current.and_then(|i| self.playlist.items.get(i)) {
                self.store.forget(&item.location);
            }
            self.next(true);
        }
        if self.last_save.elapsed() >= SAVE_EVERY {
            self.last_save = Instant::now();
            if self.player.is_playing() {
                self.remember_position();
            }
            self.store.save_async();
        }

        let f = self.sink.snapshot();
        if f.serial != self.frame_serial {
            self.frame_serial = f.serial;
            self.hdr_frame = f.width > 0 && f.format == PixelFormat::P010;
            self.direct = None;
            if f.width > 0 { self.frame_size = (f.width as f32, f.height as f32); }
            if self.hdr_frame { self.hdr_wait = None; }
            if f.width > 0 && !self.hdr_frame {
                self.direct = crate::video::SdrTexture::upload(&mut self.sdr, frame, &f);
            }
            if f.width > 0 && !self.hdr_frame && self.direct.is_none() {
                let img = egui::ColorImage::from_rgba_unmultiplied([f.width, f.height], &f.pixels);
                match &mut self.texture {
                    Some(t) if t.size() == img.size => t.set(img, TextureOptions::LINEAR),
                    _ => self.texture = Some(ctx.load_texture("video", img, TextureOptions::LINEAR)),
                }
            } else {
                self.texture = None;
            }
        }
        drop(f);
        self.apply_subtitle_margin();
        self.poll_saved_frames(ctx);
        self.poll_clip(ctx);
        if self.hdr_wait.is_some_and(|t| t.elapsed() >= HDR_FRAME_TIMEOUT) && self.player.is_playing() {
            self.hdr_wait = None;
            if let Some(item) = self.playlist.current.and_then(|i| self.playlist.items.get(i)) {
                self.hdr_failed = Some(item.location.clone());
                self.reload_current();
                self.notify("HDR: 10-битное видео не получилось, показываю как есть");
            }
        }

        if self.is_active() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let title = match self.current_title() {
            Some(t) => format!("{t} — Resumo Beta"),
            None => "Resumo Beta".to_owned(),
        };
        // Only on change: on Windows every title update repaints the window frame.
        if title != self.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }

    fn current_title(&self) -> Option<String> {
        self.playlist.current.and_then(|i| self.playlist.items.get(i)).map(|it| it.title.clone())
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        if !dropped.is_empty() {
            self.add_paths(dropped, false);
        }
        // Only real input counts: switching to another window must not bring
        // the controls (and the fullscreen title) back.
        let user_input = ctx.input(|i| {
            i.pointer.delta() != egui::Vec2::ZERO
                || i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Key { .. }
                            | egui::Event::Text(_)
                            | egui::Event::PointerButton { .. }
                            | egui::Event::MouseWheel { .. }
                            | egui::Event::Touch { .. }
                    )
                })
        });
        if user_input {
            self.last_activity = Instant::now();
        }
        if ctx.egui_wants_keyboard_input() || self.url_dialog.is_some() {
            return;
        }
        let (shift, ctrl) = ctx.input(|i| (i.modifiers.shift, i.modifiers.command));
        let pressed = |k: Key| ctx.input(|i| i.key_pressed(k));
        let step = if shift { 30_000 } else { 5_000 };
        if pressed(Key::Space) {
            self.toggle_pause();
        }
        if pressed(Key::ArrowRight) {
            self.seek_by(step);
        }
        if pressed(Key::ArrowLeft) {
            self.seek_by(-step);
        }
        if pressed(Key::ArrowUp) {
            self.set_volume(self.volume + 5);
        }
        if pressed(Key::ArrowDown) {
            self.set_volume(self.volume - 5);
        }
        if pressed(Key::M) {
            self.toggle_mute();
        }
        if pressed(Key::N) {
            self.next(false);
        }
        if pressed(Key::P) {
            self.prev();
        }
        if pressed(Key::A) {
            self.cycle_audio();
        }
        if pressed(Key::S) {
            self.cycle_subtitles();
        }
        if pressed(Key::C) {
            self.cycle_crop();
        }
        if pressed(Key::L) {
            self.toggle_playlist();
        }
        if pressed(Key::F) || pressed(Key::F11) {
            self.set_fullscreen(ctx, !self.fullscreen);
        }
        if pressed(Key::Escape) {
            if self.fullscreen {
                self.set_fullscreen(ctx, false);
            } else if self.clip.is_some() {
                self.cancel_clip();
            }
        }
        if pressed(Key::I) && self.clip_export.is_none() {
            self.mark_clip_start();
        }
        if pressed(Key::O) && !ctrl && self.clip_export.is_none() {
            self.mark_clip_end();
        }
        if ctrl && pressed(Key::O) {
            self.open_files_dialog(true);
        }
        if ctrl && pressed(Key::E) {
            self.save_frame(ctx);
        }
        if std::mem::take(&mut self.tab_pressed) {
            self.toggle_info();
        }
    }

    /// On Windows use the native move loop only after a primary drag.
    /// A secondary click still opens the menu. Shift+primary owns subtitles.
    fn hold_on_video(&mut self, ctx: &egui::Context, resp: &egui::Response) {
        let on_video = resp.is_pointer_button_down_on();
        let primary = on_video && ctx.input(|i| i.pointer.primary_down());
        let secondary = cfg!(windows) && on_video && ctx.input(|i| i.pointer.secondary_down());
        if self.drag_subtitles(ctx, resp, primary) {
            return;
        }
        let held = primary || secondary;
        if !held {
            if self.boosting {
                self.boosting = false;
                self.player.set_rate(self.rate);
            }
            self.hold_scrub = None;
            self.hold_dragged = false;
            return;
        }
        let (origin, pos, start, now) =
            ctx.input(|i| (i.pointer.press_origin(), i.pointer.interact_pos(), i.pointer.press_start_time(), i.time));
        let moved = origin.zip(pos).is_some_and(|(o, p)| o.distance(p) > HOLD_SLOP);
        if moved || self.hold_scrub.is_some() {
            if self.boosting {
                self.boosting = false;
                self.player.set_rate(self.rate);
            }
            match video_drag(cfg!(windows), primary, secondary, self.fullscreen, self.has_picture()) {
                VideoDrag::Move if !self.hold_dragged => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                VideoDrag::Scrub if self.is_active() && self.player.is_seekable() && !self.is_live() => {
                    if let Some((o, p)) = origin.zip(pos) {
                        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                        let (initial, from, last) = self.hold_scrub.unwrap_or_else(|| {
                            let ms = self.player.time();
                            (ms, o.x, ms)
                        });
                        let target = scrub_target(initial, p.x - from, resp.rect.width(), self.player.length());
                        // Apply even a short swipe on its first movement.
                        let change = (target - last).abs() >= 250;
                        if change { self.player.set_time(target); }
                        self.hold_scrub = Some((initial, from, if change { target } else { last }));
                    }
                }
                _ => {}
            }
            self.hold_dragged = true;
        } else if primary && !self.boosting && !self.hold_dragged {
            if start.is_some_and(|t| now - t >= HOLD_DELAY) {
                if self.player.is_playing() && self.has_picture() {
                    self.boosting = true;
                    self.player.set_rate(HOLD_RATE);
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
    }

    /// Shift + drag on the video moves subtitles up and down.
    /// Returns true while this drag owns the mouse button.
    fn drag_subtitles(&mut self, ctx: &egui::Context, resp: &egui::Response, held: bool) -> bool {
        let shift = ctx.input(|i| i.modifiers.shift);
        let can = self.has_picture() && self.is_active();
        if self.subtitle_drag.is_none() {
            if !held || !shift || !can || self.boosting || self.hold_scrub.is_some() || self.hold_dragged {
                if shift && can && resp.hovered() && !held {
                    ctx.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                }
                return false;
            }
            let Some(y) = ctx.input(|i| i.pointer.press_origin()).map(|p| p.y) else { return false };
            self.subtitle_drag = Some((self.subtitle_lift, y));
        }
        let Some((start, y0)) = self.subtitle_drag else { return false };
        if !held {
            self.subtitle_drag = None;
            self.store.set_subtitle_lift(self.subtitle_lift);
            return true;
        }
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        if let Some(y) = ctx.input(|i| i.pointer.interact_pos()).map(|p| p.y) {
            let shown = self.picture_rect().map_or(0.0, |r| r.height());
            if shown > 1.0 {
                // The picture may be cropped: lift is a share of the full frame.
                let (w, h) = self.frame_size;
                let full = shown / self.crop.uv_rect(w, h).height();
                self.subtitle_lift = (start + (y0 - y) / full).clamp(-SUB_LIFT_MAX_DOWN, SUB_LIFT_MAX_UP);
                self.apply_subtitle_margin();
            }
        }
        true
    }

    /// Where the picture is drawn inside the video area.
    fn picture_rect(&self) -> Option<Rect> {
        if !self.has_picture() {
            return None;
        }
        let (w, h) = self.frame_size;
        let uv = self.crop.uv_rect(w, h);
        Some(crop::fit(self.video_rect, (uv.width() * w) / (uv.height() * h)))
    }

    /// Hands the subtitle lift to libVLC in pixels of the current video.
    fn apply_subtitle_margin(&mut self) {
        let h = self.frame_size.1;
        if h < 1.0 {
            return;
        }
        let px = (self.subtitle_lift * h).round() as i32;
        if self.subtitle_margin_px != Some(px) {
            self.subtitle_margin_px = Some(px);
            self.player.set_subtitle_margin(px);
        }
    }

    fn set_subtitle_scale(&mut self, percent: i32) {
        let p = percent.clamp(*vlc::SUB_SCALE_RANGE.start(), *vlc::SUB_SCALE_RANGE.end());
        self.subtitle_scale = p;
        self.player.set_subtitle_scale(p);
        self.store.set_subtitle_scale(p);
    }

    /// "×2" at the top of the video while the hold speed-up is on, the seek
    /// target while a hold-scrub is dragging.
    fn boost_badge(&self, ui: &Ui, rect: Rect) {
        let text = if self.boosting {
            format!("Скорость {}×", trim_float(HOLD_RATE))
        } else if let Some((start, _, ms)) = self.hold_scrub {
            let delta = (ms - start) / 1000;
            format!("{} ({delta:+} с)", format_time(ms))
        } else {
            return;
        };
        let galley = ui.painter().layout_no_wrap(text, FontId::proportional(16.0), Color32::WHITE);
        let size = galley.size() + vec2(32.0, 14.0);
        let pill = Rect::from_center_size(pos2(rect.center().x, rect.top() + 24.0 + size.y / 2.0), size);
        ui.painter().rect_filled(pill, size.y / 2.0, Color32::from_black_alpha(170));
        ui.painter().galley(pill.min + vec2(16.0, 7.0), galley, Color32::WHITE);
    }

    fn toggle_info(&mut self) {
        self.show_info = !self.show_info;
        self.info = None;
    }

    /// Resizes the window to a video that just started (not when the user has
    /// it maximised or fullscreen).
    fn fit_window(&mut self, frame: &eframe::Frame, ctx: &egui::Context) {
        if !self.fit_pending || !self.has_picture() || self.video_rect.width() < 1.0 {
            return;
        }
        self.fit_pending = false;
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if self.fullscreen || maximized {
            return;
        }
        let video = match self.fit_keep.take() {
            Some(picture) => picture * ctx.pixels_per_point(),
            None => {
                let (w, h) = self.frame_size;
                let uv = self.crop.uv_rect(w, h);
                vec2(uv.width() * w, uv.height() * h)
            }
        };
        fit::fit(frame, ctx, self.video_rect, video, MIN_WINDOW);
    }

    /// Shows or hides the playlist and resizes the window by the panel's
    /// width, so the picture keeps its size and no black bars appear beside it.
    fn toggle_playlist(&mut self) {
        self.show_playlist = !self.show_playlist;
        if let Some(picture) = self.picture_rect() {
            self.fit_keep = Some(picture.size());
            self.fit_pending = true;
        }
    }

    /// The Tab overlay in the top-left corner; returns its bottom edge.
    fn info_overlay(&mut self, ui: &mut Ui, ctx: &egui::Context, rect: Rect) -> f32 {
        let top = rect.top() + if self.fullscreen { 64.0 } else { 20.0 };
        if !self.show_info || !self.is_active() {
            return top - 10.0;
        }
        if self.info.as_ref().is_none_or(|(_, at)| at.elapsed() >= INFO_REFRESH) {
            self.info = Some((self.player.media_info(), Instant::now()));
        }
        ctx.request_repaint_after(INFO_REFRESH);
        let Some((media, _)) = &self.info else { return top - 10.0 };
        let title = self.current_title().unwrap_or_default();
        let rows = info::rows(&title, media, self.frame_size, self.hdr, self.hdr_active);

        let painter = ui.painter();
        let font = FontId::proportional(15.0);
        let max_w = (rect.width() - 80.0).max(120.0);
        let labels: Vec<_> =
            rows.iter().map(|(l, _)| painter.layout_no_wrap(format!("{l}:"), font.clone(), theme::TEXT_DIM)).collect();
        let label_w = labels.iter().map(|g| g.size().x).fold(0.0, f32::max) + 10.0;
        let values: Vec<_> = rows
            .iter()
            .map(|(_, v)| painter.layout(v.clone(), font.clone(), Color32::WHITE, (max_w - label_w).max(60.0)))
            .collect();
        let width = label_w + values.iter().map(|g| g.size().x).fold(0.0, f32::max);
        let height: f32 = values.iter().map(|g| g.size().y + 4.0).sum::<f32>() - 4.0;
        let pad = vec2(18.0, 12.0);
        let panel = Rect::from_min_size(pos2(rect.left() + 20.0, top), vec2(width, height) + pad * 2.0);
        painter.rect_filled(panel, 10.0, Color32::from_black_alpha(170));
        let mut y = panel.top() + pad.y;
        for (label, value) in labels.into_iter().zip(values) {
            let h = value.size().y;
            painter.galley(pos2(panel.left() + pad.x, y), label, theme::TEXT_DIM);
            painter.galley(pos2(panel.left() + pad.x + label_w, y), value, Color32::WHITE);
            y += h + 4.0;
        }
        panel.bottom()
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    // ------------------------------------------------------------ widgets

    /// Our own window caption: drag to move, double-click to maximise, and
    /// minimise / maximise / close buttons drawn in the player's style.
    fn title_bar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let rect = ui.max_rect();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let drag = ui.interact(rect, ui.scope_id().with("caption_drag"), Sense::click_and_drag());
        if drag.double_clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        } else if drag.drag_started_by(egui::PointerButton::Primary) {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }

        ui.scope_builder(UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)), |ui| {
            ui.add_space(10.0);
            let (logo, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
            self.paint_app_icon(ui.painter(), logo);
            ui.add_space(2.0);
            ui.label(RichText::new("Resumo Beta").size(12.5).color(theme::TEXT));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if theme::caption_button(ui, Icon::Close, "Закрыть").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                let (icon, tip) =
                    if maximized { (Icon::Restore, "Свернуть в окно") } else { (Icon::Maximize, "Развернуть") };
                if theme::caption_button(ui, icon, tip).clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                if theme::caption_button(ui, Icon::Minimize, "Свернуть").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                ui.add_space(12.0);
                if let Some(t) = self.current_title() {
                    ui.add(
                        egui::Label::new(RichText::new(t).size(12.5).color(theme::TEXT_DIM))
                            .truncate()
                            .selectable(false),
                    );
                }
            });
        });
    }

    /// Lets the undecorated window be resized from its edges.
    fn resize_edges(&self, ctx: &egui::Context) {
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if self.fullscreen || maximized {
            return;
        }
        let Some(p) = ctx.input(|i| i.pointer.hover_pos()) else { return };
        let r = ctx.content_rect();
        let m = 5.0;
        let (w, e, n, s) = (p.x - r.left() < m, r.right() - p.x < m, p.y - r.top() < m, r.bottom() - p.y < m);
        use egui::{CursorIcon as C, ResizeDirection as D};
        let (dir, cursor) = match (w, e, n, s) {
            (true, _, true, _) => (D::NorthWest, C::ResizeNorthWest),
            (_, true, true, _) => (D::NorthEast, C::ResizeNorthEast),
            (true, _, _, true) => (D::SouthWest, C::ResizeSouthWest),
            (_, true, _, true) => (D::SouthEast, C::ResizeSouthEast),
            (true, ..) => (D::West, C::ResizeWest),
            (_, true, ..) => (D::East, C::ResizeEast),
            (_, _, true, _) => (D::North, C::ResizeNorth),
            (_, _, _, true) => (D::South, C::ResizeSouth),
            _ => return,
        };
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
        }
    }

    /// Draws the seek bar and returns the bottom edge of its (unhovered) track.
    fn seek_bar(&mut self, ui: &mut Ui) -> f32 {
        let live = self.live.live().copied();
        // A live stream's length is not one, and its bar is what can be rewound.
        let length = if self.is_live() { None } else { self.player.length() };
        let pos = self.seek_drag.unwrap_or_else(|| match live {
            Some(live) => live.fraction(),
            None if self.is_active() && !self.is_live() => self.player.position(),
            None => 0.0,
        });
        let can_seek = self.is_active()
            && self.player.is_seekable()
            && if self.is_live() { live.is_some_and(|l| l.can_rewind()) } else { true };
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click_and_drag());
        let hovered = resp.hovered() || resp.dragged();
        let track_h: f32 = if hovered { 16.0 } else { 12.0 };
        let radius = CornerRadius::same((track_h / 2.0) as u8);
        let track = Rect::from_center_size(rect.center(), vec2(rect.width(), track_h));
        let painter = ui.painter_at(rect.expand(12.0));
        painter.rect_filled(track, radius, Color32::from_white_alpha(56));

        let to_pos = |x: f32| ((x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
        if let Some(p) = resp.hover_pos() {
            let at = to_pos(p.x);
            paint_seek_fill(&painter, track, at, Color32::from_white_alpha(40));
            if let Some(len) = length {
                resp.clone().on_hover_text_at_pointer(format_time((len as f32 * at) as i64));
            } else if let (Some(live), true) = (live, can_seek) {
                resp.clone().on_hover_text_at_pointer(live_label(&live, Some(at)));
            }
        }
        let at_edge = live.is_some_and(|l| l.is_at_edge()) && self.seek_drag.is_none();
        let playhead = paint_seek_fill(&painter, track, pos, if at_edge { LIVE_COLOR } else { theme::ACCENT });
        // The piece marked for a clip: a band with a tick at each end.
        if let (Some(marks), Some(len)) = (self.clip, length) {
            let x = |ms: i64| track.min.x + track.width() * (ms as f32 / len as f32).clamp(0.0, 1.0);
            let tick = |x: f32| Rect::from_center_size(pos2(x, track.center().y), vec2(3.0, track_h + 8.0));
            if let Some((start, end)) = marks.range(self.player.time()) {
                let band = Rect::from_min_max(pos2(x(start), track.min.y), pos2(x(end), track.max.y));
                painter.rect_filled(band, 0.0, CLIP_COLOR.gamma_multiply(0.45));
                painter.rect_filled(tick(x(end)), 1.5, CLIP_COLOR);
            }
            painter.rect_filled(tick(x(marks.start)), 1.5, CLIP_COLOR);
        }
        if (hovered && can_seek) || self.seek_drag.is_some() {
            painter.circle_filled(pos2(playhead, track.center().y), 11.0, Color32::WHITE);
        }

        if can_seek {
            if resp.dragged() || resp.drag_started() {
                if let Some(p) = resp.interact_pointer_pos() {
                    self.seek_drag = Some(to_pos(p.x));
                }
            }
            if resp.drag_stopped() || resp.clicked() {
                let target = resp.interact_pointer_pos().map(|p| to_pos(p.x)).or(self.seek_drag);
                match target {
                    Some(t) if live.is_some() => self.seek_live(|live, clock| live.seek_to(t, clock)),
                    Some(t) => self.player.set_position(t),
                    None => {}
                }
                self.seek_drag = None;
            }
        }
        rect.center().y + 6.0
    }

    /// Seek bar on top, then the button row centred between it and `bottom`.
    fn controls(&mut self, ui: &mut Ui, ctx: &egui::Context, bottom: f32) {
        let track_bottom = self.seek_bar(ui);
        let mid = (track_bottom + bottom) / 2.0;
        let full = ui.max_rect();
        let row = Rect::from_min_max(pos2(full.left(), mid - 18.0), pos2(full.right(), mid + 18.0));
        ui.scope_builder(UiBuilder::new().max_rect(row).layout(Layout::left_to_right(Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let playing = self.player.is_playing();
            if theme::play_button(ui, playing).on_hover_text("Пауза / воспроизведение (Пробел)").clicked() {
                self.toggle_pause();
            }
            // Switching between videos only makes sense with more than one.
            let several = self.playlist.items.len() > 1;
            theme::capsule(ui, |ui| {
                if several && theme::icon_button(ui, Icon::Prev, "Предыдущий (P)", false).clicked() {
                    self.prev();
                }
                if theme::icon_button(ui, Icon::Back10, "Назад на 10 с", false).clicked() {
                    self.seek_by(-10_000);
                }
                if theme::icon_button(ui, Icon::Forward10, "Вперёд на 10 с", false).clicked() {
                    self.seek_by(10_000);
                }
                if several && theme::icon_button(ui, Icon::Next, "Следующий (N)", false).clicked() {
                    self.next(false);
                }
            });
            theme::capsule(ui, |ui| self.volume_control(ui));
            if self.is_live() {
                self.live_time(ui);
            } else {
                let time = if self.is_active() {
                    let t = self
                        .seek_drag
                        .and_then(|p| self.player.length().map(|l| (l as f32 * p) as i64))
                        .unwrap_or_else(|| self.player.time());
                    let len = self.player.length().map_or("--:--".to_owned(), format_time);
                    format!("{} / {}", format_time(t), len)
                } else {
                    "--:-- / --:--".to_owned()
                };
                theme::capsule(ui, |ui| {
                    ui.add_space(10.0);
                    ui.label(RichText::new(time).font(FontId::monospace(12.0)).color(theme::TEXT));
                    ui.add_space(10.0);
                });
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                theme::capsule(ui, |ui| {
                    let fs_icon = if self.fullscreen { Icon::ExitFullscreen } else { Icon::Fullscreen };
                    if theme::icon_button(ui, fs_icon, "Полный экран (F)", false).clicked() {
                        self.set_fullscreen(ctx, !self.fullscreen);
                    }
                    if !self.fullscreen
                        && theme::icon_button(ui, Icon::Playlist, "Плейлист (L)", self.show_playlist).clicked()
                    {
                        self.toggle_playlist();
                    }
                    if self.twitch_channel().is_some()
                        && theme::icon_button(ui, Icon::Chat, "Чат Twitch", !self.store.chat_off).clicked()
                    {
                        self.toggle_chat();
                    }
                    theme::menu_icon(ui, Icon::Folder, "Открыть", false, |ui| self.open_menu(ui));
                });
                theme::capsule(ui, |ui| {
                    theme::menu_icon(ui, Icon::Crop, "Кадрирование (C)", self.crop != Crop::None, |ui| {
                        self.crop_menu(ui)
                    });
                    theme::menu_icon_sticky(ui, Icon::Subtitles, "Субтитры (S)", false, |ui| self.subtitle_menu(ui));
                    theme::menu_icon(ui, Icon::Audio, "Аудиодорожка (A)", false, |ui| self.audio_menu(ui));
                    let speed = format!("{}×", trim_float(self.rate));
                    theme::menu_text(ui, &speed, "Скорость", |ui| self.speed_menu(ui));
                });
                if self.hdr.is_some() {
                    theme::capsule(ui, |ui| {
                        theme::menu_text(ui, "HDR", "HDR-видео", |ui| self.hdr_menu(ui));
                    });
                }
            });
        });
    }

    /// What stands in place of the time for a live stream: "LIVE" with a red
    /// dot, or how far behind it playback is; a click on that returns to live.
    fn live_time(&mut self, ui: &mut Ui) {
        let live = self.live.live().copied();
        let behind = live.filter(|l| !l.is_at_edge() || self.seek_drag.is_some());
        let text = match behind {
            Some(live) => live_label(&live, self.seek_drag),
            None => "LIVE".to_owned(),
        };
        // Dim until the stream actually plays.
        let color = if live.is_some() && behind.is_none() { LIVE_COLOR } else { theme::TEXT_DIM };
        let mut to_live = false;
        theme::capsule(ui, |ui| {
            ui.add_space(10.0);
            let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 4.0, color);
            let label = egui::Label::new(RichText::new(text).font(FontId::monospace(12.0)).color(theme::TEXT));
            if behind.is_some() {
                let r = ui.add(label.sense(Sense::click())).on_hover_text("Вернуться в прямой эфир");
                if r.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                to_live = r.clicked();
            } else {
                ui.add(label);
            }
            ui.add_space(10.0);
        });
        if to_live {
            self.seek_live(|live, clock| live.seek_to(1.0, clock));
        }
    }

    fn hdr_menu(&mut self, ui: &mut Ui) {
        let Some(info) = self.hdr else { return };
        let title = match info.transfer {
            Transfer::Pq => format!("HDR10, пик {} нит", info.peak_nits.round()),
            Transfer::Hlg => "HDR (HLG)".to_owned(),
        };
        ui.label(RichText::new(title).strong());
        ui.set_min_width(220.0);
        let on = !self.store.hdr_off;
        let can = self.hdr_gl.is_some();
        if ui
            .add_enabled(can, egui::Button::selectable(on && can, "Преобразовывать в обычное (SDR)"))
            .on_disabled_hover_text("Видеокарта не поддерживает 16-битные текстуры")
            .clicked()
        {
            ui.close();
            self.set_hdr_conversion(true);
        }
        if ui.add(egui::Button::selectable(!on || !can, "Показывать как есть")).clicked() {
            ui.close();
            self.set_hdr_conversion(false);
        }
        if on && can {
            ui.separator();
            let mut b = self.store.hdr_brightness.unwrap_or(100);
            ui.horizontal(|ui| {
                ui.label("Яркость");
                if ui.add(egui::Slider::new(&mut b, HDR_BRIGHTNESS).step_by(5.0).suffix(" %")).changed() {
                    self.store.set_hdr_brightness(b);
                }
                if b != 100 && ui.small_button("Сброс").clicked() {
                    self.store.set_hdr_brightness(100);
                }
            });
        }
        if self.hdr_failed.is_some() && self.playlist.current.is_some() && !self.hdr_active {
            ui.label(RichText::new("Не удалось получить 10-битные кадры").color(theme::TEXT_DIM).size(12.0));
        }
    }

    fn open_menu(&mut self, ui: &mut Ui) {
        if ui.button("Открыть файлы…").clicked() {
            ui.close();
            self.open_files_dialog(true);
        }
        if ui.button("Добавить папку…").clicked() {
            ui.close();
            self.open_folder_dialog();
        }
        if ui.button("Открыть ссылку…").clicked() {
            ui.close();
            self.url_dialog = Some(String::new());
        }
    }

    fn volume_control(&mut self, ui: &mut Ui) {
        let icon = if self.muted || self.volume == 0 {
            Icon::Mute
        } else if self.volume < 50 {
            Icon::Volume(1)
        } else {
            Icon::Volume(2)
        };
        if theme::icon_button(ui, icon, "Без звука (M)", false).clicked() {
            self.toggle_mute();
        }
        let mut v = self.volume as f32;
        let slider = egui::Slider::new(&mut v, 0.0..=150.0).show_value(false).trailing_fill(true);
        let resp = ui.add_sized([72.0, 16.0], slider).on_hover_text(format!("Громкость {}%", self.volume));
        if resp.changed() {
            self.set_volume(v.round() as i32);
        }
        ui.add_space(10.0);
    }

    fn audio_menu(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Аудиодорожка").strong());
        let tracks = self.player.audio_tracks();
        if tracks.is_empty() {
            ui.label(RichText::new("Нет аудиодорожек").color(theme::TEXT_DIM));
        }
        let cur = self.player.audio_track();
        for t in tracks {
            let name = if t.id < 0 { "Отключить".to_owned() } else { t.name.clone() };
            if ui.add(egui::Button::selectable(t.id == cur, name)).clicked() {
                self.player.set_audio_track(t.id);
            }
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Задержка звука");
            if delay_editor(ui, &mut self.audio_delay_ms) {
                self.player.set_audio_delay_ms(self.audio_delay_ms);
            }
        });
    }

    fn subtitle_menu(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Субтитры").strong());
        let tracks = self.player.subtitle_tracks();
        let cur = self.player.subtitle_track();
        if tracks.is_empty() {
            ui.label(RichText::new("В файле нет субтитров").color(theme::TEXT_DIM));
        }
        for t in &tracks {
            if ui.add(egui::Button::selectable(t.id == cur, track_name(t))).clicked() {
                self.player.set_subtitle_track(t.id);
                ui.close();
            }
        }
        ui.separator();
        if ui.add_enabled(self.is_active(), egui::Button::new("Загрузить из файла…")).clicked() {
            ui.close();
            self.open_subtitle_dialog();
        }
        ui.horizontal(|ui| {
            ui.label("Задержка");
            if delay_editor(ui, &mut self.subtitle_delay_ms) {
                self.player.set_subtitle_delay_ms(self.subtitle_delay_ms);
            }
        });
        ui.horizontal(|ui| {
            ui.label("Размер");
            let mut p = self.subtitle_scale;
            if ui.small_button("−").clicked() {
                p = scale_step(p, false);
            }
            ui.add(egui::DragValue::new(&mut p).range(vlc::SUB_SCALE_RANGE).speed(1).suffix(" %"));
            if ui.small_button("+").clicked() {
                p = scale_step(p, true);
            }
            if ui.small_button("0").on_hover_text("Обычный размер").clicked() {
                p = 100;
            }
            if p != self.subtitle_scale {
                self.set_subtitle_scale(p);
            }
        })
        .response
        .on_hover_text("Для текстовых субтитров (srt, vtt, встроенный текст)");
        ui.horizontal(|ui| {
            ui.label(RichText::new("Положение: Shift + перетаскивание").color(theme::TEXT_DIM));
            if ui
                .add_enabled(self.subtitle_lift != 0.0, egui::Button::new("Сбросить").small())
                .clicked()
            {
                self.subtitle_lift = 0.0;
                self.store.set_subtitle_lift(0.0);
                self.apply_subtitle_margin();
            }
        });
    }

    fn crop_menu(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Кадрирование").strong());
        if ui.add(egui::Button::selectable(self.crop == Crop::None, "Без кадрирования")).clicked() {
            self.set_crop(Crop::None);
        }
        egui::Grid::new("crop_presets").num_columns(3).spacing([4.0, 4.0]).show(ui, |ui| {
            for (i, (name, c)) in crop::PRESETS.iter().enumerate() {
                if ui.add(egui::Button::selectable(self.crop == *c, *name).min_size(vec2(64.0, 0.0))).clicked() {
                    self.set_crop(*c);
                }
                if i % 3 == 2 {
                    ui.end_row();
                }
            }
        });
        ui.separator();
        let is_custom = matches!(self.crop, Crop::Custom { .. });
        if ui.add(egui::Button::selectable(is_custom, "Вручную (обрезка краёв)")).clicked() && !is_custom {
            self.crop = Crop::Custom { left: 0.0, top: 0.0, right: 0.0, bottom: 0.0 };
        }
        if let Crop::Custom { left, top, right, bottom } = &mut self.crop {
            egui::Grid::new("crop_custom").num_columns(2).show(ui, |ui| {
                for (label, v) in [("Слева", left), ("Сверху", top), ("Справа", right), ("Снизу", bottom)] {
                    ui.label(label);
                    ui.add(egui::Slider::new(v, 0.0..=45.0).suffix(" %").fixed_decimals(0));
                    ui.end_row();
                }
            });
        }
    }

    fn audio_device_menu(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Аудиоустройство").strong());
        let devices = self.player.audio_devices();
        if devices.is_empty() {
            ui.label(RichText::new("Список появится после начала воспроизведения").color(theme::TEXT_DIM));
            return;
        }
        // An empty id is the system default device.
        let current = self.player.audio_device().or_else(|| self.store.audio_device.clone()).unwrap_or_default();
        for d in &devices {
            if ui.add(egui::Button::selectable(d.id == current, &d.name)).clicked() {
                self.set_audio_device(d);
                ui.close();
            }
        }
    }

    /// Mouse wheel over the video changes the volume.
    fn wheel_volume(&mut self, ctx: &egui::Context, rect: Rect) {
        let over = ctx.input(|i| i.pointer.hover_pos()).is_some_and(|p| rect.contains(p));
        // Events repeat when egui runs a second layout pass in the same frame.
        if !over || egui::Popup::is_any_open(ctx) || ctx.current_pass_index() > 0 {
            return;
        }
        ctx.input(|i| {
            for e in &i.events {
                if let egui::Event::MouseWheel { unit, delta, .. } = e {
                    self.wheel_acc += match unit {
                        egui::MouseWheelUnit::Point => delta.y / 40.0,
                        _ => delta.y,
                    };
                }
            }
        });
        let steps = self.wheel_acc.trunc() as i32;
        if steps != 0 {
            self.wheel_acc -= steps as f32;
            self.set_volume(self.volume + steps * VOLUME_STEP);
            self.notify(format!("Громкость {}%", self.volume));
        }
    }

    fn paint_app_icon(&self, painter: &egui::Painter, rect: Rect) {
        match &self.icon {
            Some(tex) => {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                painter.image(tex.id(), rect, uv, Color32::WHITE);
            }
            None => {
                painter.circle_filled(rect.center(), rect.width() / 2.0, theme::ACCENT);
                theme::paint_icon(painter, rect.shrink(rect.width() * 0.28), Icon::Play, Color32::WHITE);
            }
        }
    }

    fn speed_menu(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Скорость").strong());
        for &s in SPEEDS {
            let label = if s == 1.0 { "Обычная".to_owned() } else { format!("{}×", trim_float(s)) };
            if ui.add(egui::Button::selectable(self.rate == s, label)).clicked() {
                self.rate = s;
                self.player.set_rate(s);
            }
        }
    }

    // ------------------------------------------------------------------- chat

    /// The Twitch channel being played, if the current video is one.
    pub(crate) fn twitch_channel(&self) -> Option<String> {
        self.playlist.current.and_then(|i| self.playlist.items.get(i)).and_then(|item| twitch::channel(&item.location))
    }

    /// Keeps the chat connected to the channel being played, while the chat
    /// is wanted, and takes what was said in it.
    fn poll_chat(&mut self) {
        let wanted = if self.store.chat_off { None } else { self.twitch_channel() };
        if self.chat.as_ref().map(|c| c.channel()) != wanted.as_deref() {
            self.chat_log = chat::Log::default();
            self.chat = wanted.map(|channel| {
                let ctx = self.events.repaint.lock().unwrap().clone();
                chat::Chat::open(&channel, move || {
                    if let Some(ctx) = &ctx {
                        ctx.request_repaint();
                    }
                })
            });
        }
        if let Some(chat) = &self.chat {
            for event in chat.events() {
                self.chat_log.apply(event);
            }
        }
    }

    pub(crate) fn toggle_chat(&mut self) {
        let off = !self.store.chat_off;
        self.store.set_chat_off(off);
        self.store.save();
        self.notify(if off { "Чат Twitch скрыт" } else { "Чат Twitch показан" });
    }

    /// One message as text: the author in their colour, then what they said.
    fn chat_line(message: &chat::Message, size: f32, width: f32) -> egui::text::LayoutJob {
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = width;
        let font = FontId::proportional(size);
        let [r, g, b] = message.color;
        job.append(&message.name, 0.0, egui::TextFormat::simple(font.clone(), Color32::from_rgb(r, g, b)));
        job.append(&format!(": {}", message.text), 0.0, egui::TextFormat::simple(font, theme::TEXT));
        job
    }

    /// The chat in the playlist's place.
    fn chat_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Чат").strong().size(15.0).color(theme::TEXT));
            if let Some(chat) = &self.chat {
                ui.label(RichText::new(chat.channel()).color(theme::TEXT_DIM));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::icon_button(ui, Icon::Playlist, "Плейлист вместо чата", false).clicked() {
                    self.toggle_chat();
                }
            });
        });
        ui.add_space(6.0);
        let log = &self.chat_log;
        let status = match (&log.trouble, log.connected, log.messages.is_empty()) {
            (Some(why), ..) => Some(format!("Чат недоступен: {why}. Пробую ещё раз…")),
            (None, false, _) => Some("Подключаюсь к чату…".to_owned()),
            (None, true, true) => Some("В чате пока тихо".to_owned()),
            (None, true, false) => None,
        };
        if let Some(status) = status {
            ui.label(RichText::new(status).color(theme::TEXT_DIM));
            ui.add_space(4.0);
        }
        egui::ScrollArea::vertical().auto_shrink(false).stick_to_bottom(true).show(ui, |ui| {
            let width = ui.available_width();
            ui.spacing_mut().item_spacing.y = 6.0;
            for message in &self.chat_log.messages {
                ui.label(Self::chat_line(message, 14.0, width));
            }
        });
    }

    /// The latest of the chat as lines of text, the newest at the bottom of
    /// `area` and as many above it as fit. Nothing in it takes touches.
    pub(crate) fn paint_chat(&self, p: &egui::Painter, area: Rect, size: f32) {
        const LINES: usize = 12;
        let mut bottom = area.bottom();
        for message in self.chat_log.messages.iter().rev().take(LINES) {
            let galley = p.layout_job(Self::chat_line(message, size, area.width() - 16.0));
            let back = Rect::from_min_size(pos2(area.left(), bottom - galley.size().y - 6.0), galley.size() + vec2(16.0, 6.0));
            if back.top() < area.top() {
                break;
            }
            // Dark behind the text: the video may be of any brightness.
            p.rect_filled(back, 6.0, Color32::from_black_alpha(130));
            p.galley(back.min + vec2(8.0, 3.0), galley, theme::TEXT);
            bottom = back.top() - 3.0;
        }
    }

    /// The chat over the video, at its left above the control bar.
    fn chat_overlay(&self, ui: &Ui, rect: Rect) {
        if self.chat.is_none() || self.chat_in_panel {
            return;
        }
        // Clear of the camera cutout, where the screen has one.
        let safe = rect.intersect(ui.ctx().content_rect());
        let bar_h = 78.0;
        let width = (safe.width() * 0.36).clamp(220.0, 460.0).min(safe.width() - 24.0);
        let bottom = safe.bottom() - bar_h - 10.0;
        let left = safe.left() + 12.0;
        let area = Rect::from_min_max(pos2(left, bottom - safe.height() * 0.45), pos2(left + width, bottom));
        self.paint_chat(&ui.painter_at(rect), area, 14.0);
    }

    fn playlist_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Плейлист").strong().size(15.0).color(theme::TEXT));
            ui.label(RichText::new(format!("{}", self.playlist.items.len())).color(theme::TEXT_DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // The chat was turned off: the way back to it.
                if self.store.chat_off
                    && self.twitch_channel().is_some()
                    && theme::icon_button(ui, Icon::Chat, "Чат Twitch", false).clicked()
                {
                    self.toggle_chat();
                }
                theme::menu_icon(ui, Icon::More, "Действия", false, |ui| {
                    if ui.button("Добавить файлы…").clicked() {
                        ui.close();
                        self.open_files_dialog(false);
                    }
                    if ui.button("Добавить папку…").clicked() {
                        ui.close();
                        self.open_folder_dialog();
                    }
                    if ui.button("Добавить ссылку…").clicked() {
                        ui.close();
                        self.url_dialog = Some(String::new());
                    }
                    ui.separator();
                    if ui.button("Сохранить как M3U…").clicked() {
                        ui.close();
                        self.save_playlist_dialog();
                    }
                    if ui.button("Очистить").clicked() {
                        ui.close();
                        self.stop();
                        self.playlist.clear();
                        self.selected = None;
                    }
                });
                let (rep_icon, rep_tip) = match self.playlist.repeat {
                    Repeat::Off => (Icon::Repeat, "Повтор: выкл"),
                    Repeat::All => (Icon::Repeat, "Повтор: весь список"),
                    Repeat::One => (Icon::RepeatOne, "Повтор: один трек"),
                };
                if theme::icon_button(ui, rep_icon, rep_tip, self.playlist.repeat != Repeat::Off).clicked() {
                    self.playlist.repeat = match self.playlist.repeat {
                        Repeat::Off => Repeat::All,
                        Repeat::All => Repeat::One,
                        Repeat::One => Repeat::Off,
                    };
                }
                if theme::icon_button(ui, Icon::Shuffle, "Перемешать", self.playlist.shuffle).clicked() {
                    self.playlist.shuffle = !self.playlist.shuffle;
                }
            });
        });
        ui.add_space(6.0);

        if self.playlist.items.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("Пусто").color(theme::TEXT_DIM));
                ui.label(RichText::new("Перетащите файлы или папку в окно").small().color(theme::TEXT_DIM));
                ui.add_space(8.0);
                if theme::pill(ui, Some(Icon::Plus), "Добавить файлы").clicked() {
                    self.open_files_dialog(false);
                }
                ui.add_space(6.0);
                if theme::pill_secondary(ui, Some(Icon::Folder), "Добавить папку").clicked() {
                    self.open_folder_dialog();
                }
                ui.add_space(6.0);
                if theme::pill_secondary(ui, Some(Icon::Link), "Добавить ссылку").clicked() {
                    self.url_dialog = Some(String::new());
                }
            });
            return;
        }

        let mut action: Option<RowAction> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, 34.0, self.playlist.items.len(), |ui, range| {
            for i in range {
                let item = &self.playlist.items[i];
                let current = self.playlist.current == Some(i);
                let selected = self.selected == Some(i);
                let r = theme::playlist_row(ui, i, &item.title, item.duration.map(format_time), current, selected);
                if r.row.double_clicked() {
                    action = Some(RowAction::Play(i));
                } else if r.row.clicked() {
                    action = Some(RowAction::Select(i));
                }
                if r.remove {
                    action = Some(RowAction::Remove(i));
                }
                r.row.context_menu(|ui| {
                    if ui.button("Воспроизвести").clicked() {
                        action = Some(RowAction::Play(i));
                        ui.close();
                    }
                    if ui.add_enabled(i > 0, egui::Button::new("Выше")).clicked() {
                        action = Some(RowAction::Move(i, i - 1));
                        ui.close();
                    }
                    if ui.add_enabled(i + 1 < self.playlist.items.len(), egui::Button::new("Ниже")).clicked() {
                        action = Some(RowAction::Move(i, i + 1));
                        ui.close();
                    }
                    if ui.button("Удалить").clicked() {
                        action = Some(RowAction::Remove(i));
                        ui.close();
                    }
                });
            }
        });
        match action {
            Some(RowAction::Play(i)) => self.play_index(i),
            Some(RowAction::Select(i)) => self.selected = Some(i),
            Some(RowAction::Move(a, b)) => {
                self.playlist.move_item(a, b);
                if self.selected == Some(a) {
                    self.selected = Some(b);
                }
            }
            Some(RowAction::Remove(i)) => {
                let was_current = self.playlist.current == Some(i);
                self.playlist.remove(i);
                self.selected = None;
                if was_current {
                    self.probing = None;
                    self.resolving = None;
                    self.player.stop();
                    self.events.reset();
                    self.sink.clear();
                }
            }
            None => {}
        }
    }

    fn video_area(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let rect = ui.max_rect();
        self.video_rect = rect;
        let resp = ui.allocate_rect(rect, Sense::click_and_drag());
        self.wheel_volume(ctx, rect);
        ui.painter().rect_filled(rect, 0.0, Color32::BLACK);

        if self.has_picture() {
            let (w, h) = self.frame_size;
            let uv = self.crop.uv_rect(w, h);
            let aspect = (uv.width() * w) / (uv.height() * h);
            let target = crop::fit(rect, aspect);
            match (self.direct.or_else(|| self.texture.as_ref().map(|t| t.id())), &self.hdr_gl, self.hdr) {
                (Some(tex), _, _) => {
                    ui.painter().image(tex, target, uv, Color32::WHITE);
                }
                (None, Some(renderer), Some(info)) => {
                    hdr_gl::paint(ui, renderer, &self.sink, target, uv, info, self.hdr_white());
                }
                _ => {}
            }
        } else if !self.is_active() {
            let c = rect.center() - vec2(0.0, 30.0);
            self.paint_app_icon(ui.painter(), Rect::from_center_size(c - vec2(0.0, 24.0), vec2(72.0, 72.0)));
            ui.painter().text(
                c + vec2(0.0, 34.0),
                Align2::CENTER_CENTER,
                "Перетащите сюда видео или щёлкните, чтобы открыть",
                FontId::proportional(14.0),
                theme::TEXT_DIM,
            );
        } else if !self.player.is_playing() {
            // Audio-only media or still opening.
            if let Some(t) = self.current_title() {
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, t, FontId::proportional(18.0), theme::TEXT_DIM);
            }
        }

        // Big play button in the middle while paused.
        let mut over_play = false;
        if self.is_active() && !self.player.is_playing() && self.has_picture() {
            over_play = resp.hover_pos().is_some_and(|p| p.distance(rect.center()) <= 32.0);
            let shade = if over_play { 200 } else { 140 };
            ui.painter().circle_filled(rect.center(), 32.0, Color32::from_black_alpha(shade));
            let icon = Rect::from_center_size(rect.center() + vec2(2.0, 0.0), vec2(26.0, 26.0));
            theme::paint_icon(ui.painter(), icon, Icon::Play, if over_play { theme::ACCENT_HOVER } else { Color32::WHITE });
            if over_play {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }

        if resp.double_clicked() {
            self.set_fullscreen(ctx, !self.fullscreen);
        } else if resp.clicked() && !self.is_active() {
            self.open_files_dialog(true);
        } else if resp.clicked() && over_play {
            self.toggle_pause();
        }
        self.hold_on_video(ctx, &resp);
        // The right-click menu and its submenus are slightly see-through.
        // Menus take their background from the global style when shown.
        let solid = ctx.global_style().visuals.window_fill;
        ctx.global_style_mut(|s| s.visuals.window_fill = solid.gamma_multiply(MENU_OPACITY));
        resp.context_menu(|ui| {
            ui.set_min_width(200.0);
            ui.menu_button("Аудиодорожка", |ui| self.audio_menu(ui));
            // Stays open while − / + are clicked; picking a track closes it.
            egui::containers::menu::SubMenuButton::new("Субтитры")
                .config(egui::containers::menu::MenuConfig::default().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside))
                .ui(ui, |ui| self.subtitle_menu(ui));
            ui.menu_button("Кадрирование", |ui| self.crop_menu(ui));
            ui.menu_button("Скорость", |ui| self.speed_menu(ui));
            ui.menu_button("Аудиоустройство", |ui| self.audio_device_menu(ui));
            if self.hdr.is_some() {
                ui.menu_button("HDR", |ui| self.hdr_menu(ui));
            }
            ui.separator();
            if ui
                .add_enabled(self.has_picture(), egui::Button::new("Сохранить кадр").shortcut_text("Ctrl+E"))
                .clicked()
            {
                ui.close();
                self.save_frame(ctx);
            }
            if ui.button("Папка с кадрами").clicked() {
                ui.close();
                self.open_frames_folder();
            }
            if self.clip.is_none() {
                let can = self.is_active() && self.player.is_seekable() && !self.is_live();
                if ui.add_enabled(can, egui::Button::new("Сделать клип").shortcut_text("I")).clicked() {
                    ui.close();
                    self.mark_clip_start();
                }
            } else if ui.button("Отменить клип").clicked() {
                ui.close();
                self.cancel_clip();
            }
            if ui.button("Папка с клипами").clicked() {
                ui.close();
                self.open_clips_folder();
            }
            let info = if self.show_info { "Скрыть информацию" } else { "Информация о видео" };
            if ui.add_enabled(self.is_active(), egui::Button::new(info).shortcut_text("Tab")).clicked() {
                ui.close();
                self.toggle_info();
            }
            ui.separator();
            if ui.button("Открыть файлы…").clicked() {
                ui.close();
                self.open_files_dialog(true);
            }
            if ui.add_enabled(self.is_active(), egui::Button::new("Стоп")).clicked() {
                ui.close();
                self.stop();
            }
            if ui.button(if self.fullscreen { "Выйти из полного экрана" } else { "Полный экран" }).clicked() {
                ui.close();
                self.set_fullscreen(ctx, !self.fullscreen);
            }
        });
        ctx.global_style_mut(|s| s.visuals.window_fill = solid);

        self.chat_overlay(ui, rect);
        self.overlay_controls(ui, ctx, rect);
        self.clip_panel(ui, ctx, rect);
        let info_bottom = self.info_overlay(ui, ctx, rect);
        self.boost_badge(ui, rect);

        // Short on-screen message (track switched, crop changed, ...).
        if let Some((text, at)) = &self.status {
            let age = at.elapsed().as_secs_f32();
            if age < 2.0 {
                let alpha = (1.0 - (age - 1.5).max(0.0) * 2.0).clamp(0.0, 1.0);
                let galley = ui.painter().layout_no_wrap(text.clone(), FontId::proportional(20.0), Color32::WHITE);
                // Below the info overlay, or the video title in fullscreen.
                let bubble = Rect::from_min_size(pos2(rect.left() + 20.0, info_bottom + 10.0), galley.size() + vec2(36.0, 20.0));
                ui.painter().rect_filled(bubble, 10.0, Color32::from_black_alpha((170.0 * alpha) as u8));
                ui.painter().galley(bubble.min + vec2(18.0, 10.0), galley, Color32::WHITE.gamma_multiply(alpha));
                ctx.request_repaint();
            } else {
                self.status = None;
            }
        }
    }

    /// The control bar: translucent, drawn over the bottom of the video and
    /// faded out while the video plays and the mouse is idle.
    fn overlay_controls(&mut self, ui: &mut Ui, ctx: &egui::Context, rect: Rect) {
        let bar = Rect::from_min_max(pos2(rect.left(), rect.bottom() - 78.0), rect.max);
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let over_bar = pointer.is_some_and(|p| bar.expand(12.0).contains(p));
        let visible = !self.is_active()
            || !self.player.is_playing()
            || over_bar
            || self.seek_drag.is_some()
            || self.last_activity.elapsed() < HIDE_CONTROLS_AFTER
            || egui::Popup::is_any_open(ctx);
        let alpha = ctx.animate_bool_with_time(egui::Id::unique("controls_fade"), visible, 0.2);
        if visible {
            ctx.request_repaint_after(HIDE_CONTROLS_AFTER);
        } else if pointer.is_some_and(|p| rect.contains(p)) {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        if alpha <= 0.01 {
            return;
        }

        // In fullscreen there is no title bar, so show the title on the video,
        // on a capsule like the controls rather than a darkened band.
        if self.fullscreen {
            if let Some(t) = self.current_title() {
                let max_w = (rect.width() - 80.0).max(100.0);
                let white = Color32::WHITE.gamma_multiply(alpha);
                let galley = ui.painter().layout(t, FontId::proportional(15.0), white, max_w);
                let pill = Rect::from_min_size(rect.left_top() + vec2(16.0, 14.0), galley.size() + vec2(32.0, 16.0));
                ui.painter().rect_filled(pill, 18.0, theme::CAPSULE.gamma_multiply(alpha));
                ui.painter().galley(pill.min + vec2(16.0, 8.0), galley, white);
            }
        }

        let inner = bar.shrink2(vec2(14.0, 4.0));
        ui.scope_builder(UiBuilder::new().max_rect(inner).layout(Layout::top_down(Align::Min)), |ui| {
            ui.multiply_opacity(alpha);
            self.controls(ui, ctx, bar.bottom());
        });
    }

    fn url_window(&mut self, ctx: &egui::Context) {
        let Some(mut url) = self.url_dialog.take() else { return };
        let mut open = true;
        let mut submit = false;
        egui::Window::new("Открыть поток")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("Адрес (http, https, rtsp, udp, …)");
                let r = ui.add(egui::TextEdit::singleline(&mut url).desired_width(380.0).hint_text("https://…"));
                r.request_focus();
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    submit = true;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if theme::pill(ui, None, "Открыть").clicked() {
                        submit = true;
                    }
                });
            });
        if submit && !url.trim().is_empty() {
            self.playlist.add_location(&url);
            self.play_index(self.playlist.items.len() - 1);
            // A stream is for watching: give it the whole window.
            self.show_playlist = false;
        } else if open && !ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.url_dialog = Some(url);
        }
    }
}

enum RowAction {
    Play(usize),
    Select(usize),
    Move(usize, usize),
    Remove(usize),
}

impl eframe::App for PlayerApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.remember_position();
        self.store.save();
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if self.url_dialog.is_some() {
            return;
        }
        raw.events.retain(|e| match e {
            egui::Event::Key { key: Key::Tab, pressed, modifiers, .. } if modifiers.is_none() => {
                self.tab_pressed |= *pressed;
                false
            }
            _ => true,
        });
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let _pass = self.player.snapshot.begin();
        let ctx = ui.ctx().clone();
        self.poll(&ctx, frame);
        self.handle_input(&ctx);
        match self.thumb_bar.update(frame, &ctx, self.player.is_playing(), self.playlist.items.len()) {
            Some(taskbar::Action::Prev) => self.prev(),
            Some(taskbar::Action::PlayPause) => self.toggle_pause(),
            Some(taskbar::Action::Next) => self.next(false),
            None => {}
        }
        self.keep_awake.set(match (self.player.is_playing(), self.has_picture()) {
            (false, _) => awake::Need::Nothing,
            (true, false) => awake::Need::System,
            (true, true) => awake::Need::Display,
        });

        if !self.fullscreen {
            egui::Panel::top("title_bar")
                .exact_size(32.0)
                .frame(egui::Frame::new().fill(theme::BG))
                .show_separator_line(false)
                .show(ui, |ui| self.title_bar(ui, &ctx));
        }
        // With the playlist open the chat takes its place; otherwise it is
        // drawn over the video.
        self.chat_in_panel = self.show_playlist && !self.fullscreen && self.chat.is_some();
        if self.show_playlist && !self.fullscreen {
            egui::Panel::right("playlist")
                .resizable(true)
                .default_size(280.0)
                .size_range(200.0..=520.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .inner_margin(Margin::same(10))
                        .stroke(Stroke::new(1.0, theme::BORDER)),
                )
                .show(ui, |ui| if self.chat_in_panel { self.chat_panel(ui) } else { self.playlist_panel(ui) });
        }
        egui::CentralPanel::no_frame().show(ui, |ui| self.video_area(ui, &ctx));
        self.fit_window(frame, &ctx);
        // While a video plays, draw at the screen's own rate rather than only
        // on new frames and mouse moves: screens with variable refresh rate
        // (G-Sync, FreeSync) visibly flicker when the frame rate keeps jumping.
        if self.player.is_playing() {
            ctx.request_repaint();
        }
        self.url_window(&ctx);
        self.resize_edges(&ctx);
        #[cfg(windows)]
        {
            static FIRST_UI: std::sync::Once = std::sync::Once::new();
            FIRST_UI.call_once(|| crate::startup::stage("First UI frame ready"));
            if self.has_picture() {
                static FIRST_VIDEO: std::sync::Once = std::sync::Once::new();
                FIRST_VIDEO.call_once(|| crate::startup::stage("First video frame ready"));
            }
        }
    }
}

enum ClipAction {
    Start,
    End,
    Preview,
    Save,
    Cancel,
}

/// "Pictures\Resumo" for a file saved there: enough to find it, short
/// enough for the on-screen message.
fn short_folder(file: &Path) -> PathBuf {
    let dir = file.parent().unwrap_or(file);
    match (dir.parent().and_then(Path::file_name), dir.file_name()) {
        (Some(parent), Some(name)) => Path::new(parent).join(name),
        _ => dir.to_path_buf(),
    }
}

/// "12 с", "1 мин 05 с": how long a clip is.
/// How far behind live a stream is, or would be at `fraction` of its seek bar.
fn live_label(live: &live::Live, fraction: Option<f32>) -> String {
    let behind = match fraction {
        Some(f) => (live.depth() as f32 * (1.0 - f.clamp(0.0, 1.0))) as i64,
        None => live.behind(),
    };
    if behind < 500 {
        "LIVE".to_owned()
    } else {
        live::format_behind(behind)
    }
}

fn format_length(ms: i64) -> String {
    let s = (ms.max(0) + 500) / 1000;
    if s < 60 {
        format!("{s} с")
    } else {
        format!("{} мин {:02} с", s / 60, s % 60)
    }
}

fn track_name(t: &vlc::Track) -> String {
    if t.id < 0 {
        "Отключить".to_owned()
    } else {
        t.name.clone()
    }
}

/// Next subtitle size for − / +: steps of 10 % near 100 %, 25 % further out.
fn scale_step(percent: i32, up: bool) -> i32 {
    let step = if (percent - 100).abs() < 50 || (percent == 150 && !up) || (percent == 50 && up) { 10 } else { 25 };
    let next = if up { (percent / step + 1) * step } else { (percent + step - 1) / step * step - step };
    next.clamp(*vlc::SUB_SCALE_RANGE.start(), *vlc::SUB_SCALE_RANGE.end())
}

/// `-100 ms [ 0 ] +100 ms` editor; returns true when the value changed.
fn delay_editor(ui: &mut Ui, ms: &mut i64) -> bool {
    let before = *ms;
    if ui.small_button("−").clicked() {
        *ms -= 100;
    }
    ui.add(egui::DragValue::new(ms).speed(10).suffix(" мс"));
    if ui.small_button("+").clicked() {
        *ms += 100;
    }
    if ui.small_button("0").on_hover_text("Сбросить").clicked() {
        *ms = 0;
    }
    *ms != before
}

/// Keep the track's round cap even when only a sliver has played. A
/// narrower rectangle would shrink its corner radius (or become a line).
/// Return the actual playhead, independent of the width used for painting.
fn paint_seek_fill(p: &egui::Painter, track: Rect, fraction: f32, color: Color32) -> f32 {
    if !track.is_positive() || !fraction.is_finite() || fraction <= 0.0 {
        return track.left();
    }
    let end = (track.left() + track.width() * fraction.min(1.0)).min(track.right());
    let radius = track.height() / 2.0;
    if end - track.left() < track.height() {
        let cap = track.with_max_x((track.left() + track.height()).min(track.right()));
        p.with_clip_rect(p.clip_rect().with_max_x(end)).rect_filled(cap, radius, color);
    } else {
        p.rect_filled(track.with_max_x(end), radius, color);
    }
    end
}

pub fn format_time(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn trim_float(v: f32) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_mouse_bindings() {
        use VideoDrag::*;
        assert_eq!(video_drag(true, true, false, false, true), Move);
        assert_eq!(video_drag(true, true, false, true, true), Ignore);
        assert_eq!(video_drag(true, false, true, true, true), Scrub);
        assert_eq!(video_drag(true, false, true, false, true), Scrub);
        assert_eq!(video_drag(false, true, false, false, true), Scrub);
        assert_eq!(video_drag(false, false, true, false, true), Ignore);
        assert_eq!(scrub_target(30_000, 100., 1000., Some(60_000)), 42_000);
        assert_eq!(scrub_target(30_000, -500., 1000., Some(60_000)), 0);
        assert_eq!(scrub_target(30_000, 500., 1000., Some(60_000)), 60_000);
    }

    #[test]
    fn secondary_swipe_does_not_click_menu() {
        use egui::{Event, PointerButton, RawInput};
        let ctx = egui::Context::default();
        let mut frame = |events: Vec<Event>| {
            let mut state = (false, false);
            let output = ctx.run_ui(RawInput { events, ..Default::default() }, |ui| {
                let area = ui.allocate_rect(ui.max_rect(), Sense::click_and_drag());
                state = (area.is_pointer_button_down_on() && ui.input(|i| i.pointer.secondary_down()), area.secondary_clicked());
            });
            output.drop_without_applying_deltas();
            state
        };
        let button = |x, pressed| Event::PointerButton {
            pos: pos2(x, 40.), button: PointerButton::Secondary, pressed, modifiers: Default::default(),
        };
        frame(vec![]);
        frame(vec![Event::PointerMoved(pos2(40.,40.)), button(40., true)]);
        assert!(frame(vec![Event::PointerMoved(pos2(120.,40.))]).0);
        assert!(!frame(vec![button(120., false)]).1);
        frame(vec![button(120., true)]);
        assert!(frame(vec![button(120., false)]).1);
    }

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(0), "00:00");
        assert_eq!(format_time(65_400), "01:05");
        assert_eq!(format_time(3_725_000), "1:02:05");
        assert_eq!(trim_float(1.5), "1.5");
        assert_eq!(trim_float(1.15), "1.15");
        assert_eq!(trim_float(2.0), "2");
    }

    #[test]
    fn subtitle_scale_steps() {
        assert_eq!(scale_step(100, true), 110);
        assert_eq!(scale_step(100, false), 90);
        assert_eq!(scale_step(140, true), 150);
        assert_eq!(scale_step(150, true), 175);
        assert_eq!(scale_step(175, false), 150);
        assert_eq!(scale_step(150, false), 140);
        assert_eq!(scale_step(60, false), 50);
        assert_eq!(scale_step(50, false), 25);
        assert_eq!(scale_step(25, true), 50);
        assert_eq!(scale_step(50, true), 60);
        assert_eq!(scale_step(105, true), 110);
        assert_eq!(scale_step(500, true), 500);
        assert_eq!(scale_step(10, false), 10);
    }
}
