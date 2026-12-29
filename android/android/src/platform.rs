//! The few things the player needs from Android itself, reached through JNI
//! from Rust: storage permission, screen brightness and orientation,
//! picture-in-picture (with its pause/play button), the clipboard, the intent the app was opened with,
//! Wi-Fi multicast for network discovery, starting libVLC's Java side, and
//! the player on the lock screen (`Playback` and `PlaybackService`, the
//! app's only Java code, in `android/java`).

use std::ffi::{c_void, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use winit::platform::android::activity::AndroidApp;
use jni::objects::{GlobalRef, JObject, JString, JValue};
use jni::{JNIEnv, JavaVM};

static APP: OnceLock<AndroidApp> = OnceLock::new();

const SCREEN_ORIENTATION_UNSPECIFIED: i32 = -1;
const SCREEN_ORIENTATION_SENSOR_LANDSCAPE: i32 = 6;

pub fn init(app: &AndroidApp) {
    let _ = APP.set(app.clone());
    if let Some(dir) = app.internal_data_path() {
        setup_fontconfig(&dir);
        let _ = crate::store::ANDROID_DATA_DIR.set(dir);
    }
    start_libvlc_jni();
    use_cutout_area();
    playback_init();
}

// ------------------------------------------------------------------ playback

/// A press on the lock screen, in the notification or on headphones.
#[derive(Clone, Copy, Debug)]
pub enum MediaAction {
    Play,
    Pause,
    Toggle,
    Next,
    Prev,
    /// To this many ms.
    SeekTo(i64),
    /// By this many ms.
    SeekBy(i64),
    Stop,
}

static PLAYBACK_CLASS: OnceLock<GlobalRef> = OnceLock::new();
static MEDIA_ACTIONS: std::sync::Mutex<Vec<MediaAction>> = std::sync::Mutex::new(Vec::new());
// Process the launch URI on the first frame and later ones only on demand.
static VIEW_PENDING: AtomicBool = AtomicBool::new(true);
static MEDIA_WAKE: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

extern "system" fn playback_action(_env: JNIEnv, _class: jni::objects::JClass, code: jni::sys::jint, arg: jni::sys::jlong) {
    let action = match code {
        1 => MediaAction::Play,
        2 => MediaAction::Pause,
        7 => MediaAction::Toggle,
        8 => {
            VIEW_PENDING.store(true, Ordering::Release);
            if let Some(wake) = MEDIA_WAKE.get() { wake(); }
            return;
        }
        3 => MediaAction::Next,
        4 => MediaAction::Prev,
        5 if arg == -10001 => MediaAction::SeekBy(10_000),
        5 if arg == -10002 => MediaAction::SeekBy(-10_000),
        5 => MediaAction::SeekTo(arg.max(0)),
        6 => MediaAction::Stop,
        _ => return,
    };
    log::info!("media button: {action:?}");
    if let Ok(mut q) = MEDIA_ACTIONS.lock() {
        q.push(action);
    }
    if let Some(wake) = MEDIA_WAKE.get() {
        wake();
    }
}

/// Sets up the media session (see `Playback.java`).
fn playback_init() {
    let class = with_env(|env, activity| {
        let loader = env.call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
        let name = env.new_string("org.resumo.app.Playback")?;
        let class = env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?.l()?;
        let class = jni::objects::JClass::from(class);
        env.register_native_methods(
            &class,
            &[jni::NativeMethod { name: "action".into(), sig: "(IJ)V".into(), fn_ptr: playback_action as *mut c_void }],
        )?;
        let icon = env.byte_array_from_slice(crate::ICON_PNG)?;
        env.call_static_method(&class, "init", "(Landroid/app/Activity;[B)V", &[JValue::Object(activity), JValue::Object(&icon)])?;
        env.new_global_ref(class)
    });
    match class {
        Some(c) => {
            let _ = PLAYBACK_CLASS.set(c);
        }
        None => log::warn!("no media session: Playback class missing"),
    }
}

/// Called when a press comes in (from any thread).
pub fn on_media_action(wake: impl Fn() + Send + Sync + 'static) {
    let _ = MEDIA_WAKE.set(Box::new(wake));
}

pub fn take_media_actions() -> Vec<MediaAction> {
    MEDIA_ACTIONS.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

/// What the lock screen and the notification show. `title` None: nothing
/// loaded, they go away.
pub fn publish_playback(title: Option<&str>, subtitle: &str, playing: bool, position_ms: i64, length_ms: Option<i64>, rate: f32) {
    let Some(class) = PLAYBACK_CLASS.get() else { return };
    with_env(|env, _| {
        let t = env.new_string(title.unwrap_or(""))?;
        let sub = env.new_string(subtitle)?;
        let class = <&jni::objects::JClass>::from(class.as_obj());
        env.call_static_method(
            class,
            "update",
            "(ZLjava/lang/String;Ljava/lang/String;ZJJF)V",
            &[
                JValue::Bool(title.is_some() as u8),
                JValue::Object(&t),
                JValue::Object(&sub),
                JValue::Bool(playing as u8),
                JValue::Long(position_ms.max(0)),
                JValue::Long(length_ms.unwrap_or(-1)),
                JValue::Float(rate),
            ],
        )?;
        Ok(())
    });
}

/// Whether the screen is off or locked (the app keeps playing then).
pub fn screen_locked() -> bool {
    with_env(|env, activity| {
        let name = env.new_string("power")?;
        let pm = env.call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?.l()?;
        let interactive = env.call_method(&pm, "isInteractive", "()Z", &[])?.z()?;
        let name = env.new_string("keyguard")?;
        let km = env.call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?.l()?;
        let locked = env.call_method(&km, "isKeyguardLocked", "()Z", &[])?.z()?;
        Ok(!interactive || locked)
    })
    .unwrap_or(false)
}

/// Android 13+: asks once for notifications, where the player shows its
/// controls (some phones keep media controls off the lock screen without it).
pub fn request_notifications() {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if sdk_int() < 33 || ASKED.swap(true, Ordering::SeqCst) || permission_granted("android.permission.POST_NOTIFICATIONS") {
        return;
    }
    with_env(|env, activity| {
        let perm = env.new_string("android.permission.POST_NOTIFICATIONS")?;
        let arr = env.new_object_array(1, "java/lang/String", &perm)?;
        env.call_method(activity, "requestPermissions", "([Ljava/lang/String;I)V", &[JValue::Object(&arr), JValue::Int(7)])?;
        Ok(())
    });
}

/// libVLC's subtitle renderer (freetype, and libass for ASS) finds fonts
/// through fontconfig, which has no configuration on Android. Point it at the
/// system fonts, with its cache in the app's folder.
fn setup_fontconfig(data_dir: &Path) {
    let conf = data_dir.join("fonts.conf");
    let cache = data_dir.join("fontconfig-cache");
    let fonts = data_dir.join("fonts");
    link_subtitle_fonts(&fonts);
    let text = format!(
        r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <dir>{}</dir>
  <cachedir>{}</cachedir>
  <alias><family>sans-serif</family><prefer><family>Roboto</family><family>Roboto Static</family><family>Droid Sans</family></prefer></alias>
  <alias><family>serif</family><prefer><family>Noto Serif</family></prefer></alias>
  <alias><family>Arial</family><prefer><family>Roboto</family></prefer></alias>
</fontconfig>
"#,
        fonts.display(),
        cache.display()
    );
    if std::fs::read_to_string(&conf).ok().as_deref() != Some(text.as_str()) {
        let _ = std::fs::create_dir_all(data_dir);
        let _ = std::fs::write(&conf, text);
    }
    // Set before libVLC starts, which is what reads them.
    std::env::set_var("FONTCONFIG_FILE", &conf);
    std::env::set_var("FONTCONFIG_PATH", data_dir);

    // The first scan of the fonts takes a moment; do it now in
    // the background (libVLC exports fontconfig) rather than when the first
    // subtitle appears.
    std::thread::Builder::new()
        .name("font-cache".into())
        .spawn(|| unsafe {
            if let Some(f) = vlc_symbol("FcInit") {
                let fc_init: unsafe extern "C" fn() -> i32 = std::mem::transmute(f);
                fc_init();
            }
        })
        .ok();
}

/// Fills `dir` with links to the system fonts subtitles need. Fontconfig
/// reads every font in the folders it is given, all of each font's faces and
/// glyphs, before it writes its cache: given all of `/system/fonts` (the CJK
/// collections and dozens of variable fonts on recent Android), that kept a
/// core busy for minutes after every start, and the cache was never written
/// if the app was closed before the scan finished.
fn link_subtitle_fonts(dir: &Path) {
    const WANTED: [&str; 6] = ["Roboto-", "RobotoStatic-", "DroidSans", "NotoSerif-", "NotoNaskhArabic-", "NotoSansHebrew-"];
    let _ = std::fs::create_dir_all(dir);
    for sys in ["/system/fonts", "/product/fonts"] {
        let Ok(entries) = std::fs::read_dir(sys) else { continue };
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(n) = name.to_str() else { continue };
            if WANTED.iter().any(|w| n.starts_with(w)) && (n.ends_with(".ttf") || n.ends_with(".otf")) {
                let link = dir.join(n);
                if std::fs::symlink_metadata(&link).is_err() {
                    let _ = std::os::unix::fs::symlink(e.path(), &link);
                }
            }
        }
    }
}

/// A symbol exported by libvlc.so.
fn vlc_symbol(name: &str) -> Option<*mut c_void> {
    let lib_name = CString::new("libvlc.so").unwrap();
    let sym = CString::new(name).ok()?;
    unsafe {
        let lib = libc::dlopen(lib_name.as_ptr(), libc::RTLD_NOW);
        if lib.is_null() {
            log::error!("libvlc.so is not loaded");
            return None;
        }
        let f = libc::dlsym(lib, sym.as_ptr());
        (!f.is_null()).then_some(f)
    }
}

fn app() -> &'static AndroidApp {
    APP.get().expect("platform::init is called first")
}

fn vm() -> JavaVM {
    // SAFETY: the pointer is the process's JavaVM, valid for its lifetime.
    unsafe { JavaVM::from_raw(app().vm_as_ptr() as *mut jni::sys::JavaVM) }.expect("valid JavaVM")
}

/// Runs `f` with a JNI env for this thread and the activity object. Java
/// exceptions are logged and cleared, and turn into `None`. Local references
/// are freed on return (the thread stays attached, so nothing else would).
pub(crate) fn with_env<R>(f: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<R>) -> Option<R> {
    let vm = vm();
    let mut env = vm.attach_current_thread_permanently().ok()?;
    // SAFETY: a global reference owned by the NativeActivity glue.
    let activity = unsafe { JObject::from_raw(app().activity_as_ptr() as jni::sys::jobject) };
    let result = env.with_local_frame(32, |env| f(env, &activity));
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    match result {
        Ok(r) => Some(r),
        Err(e) => {
            log::warn!("JNI call failed: {e}");
            None
        }
    }
}

/// Runs `f` on the activity's main thread, the one Android views belong to.
pub(crate) fn on_main_thread(f: impl FnOnce() + Send + 'static) {
    app().run_on_java_main_thread(Box::new(f));
}

/// libVLC's audio (AudioTrack, AAudio) and hardware decoding (MediaCodec)
/// modules talk to Java. They find the JavaVM through `JNI_OnLoad`, which
/// Java would call on `System.loadLibrary("vlc")`; here the library is linked
/// directly, so call it ourselves.
fn start_libvlc_jni() {
    type OnLoad = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
    // The current thread must be attached for JNI_OnLoad's GetEnv.
    if with_env(|_, _| Ok(())).is_none() {
        return;
    }
    let Some(f) = vlc_symbol("JNI_OnLoad") else {
        log::warn!("libvlc.so has no JNI_OnLoad");
        return;
    };
    unsafe {
        let on_load: OnLoad = std::mem::transmute(f);
        let version = on_load(app().vm_as_ptr(), std::ptr::null_mut());
        log::info!("libVLC JNI_OnLoad -> {version:#x}");
    }
}

pub fn sdk_int() -> i32 {
    static SDK: OnceLock<i32> = OnceLock::new();
    *SDK.get_or_init(|| {
        with_env(|env, _| env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?.i()).unwrap_or(0)
    })
}

/// Whether the app may read the shared storage: every file (Android 11+
/// "All files access"), or at least videos and music, when "All files
/// access" was refused or the phone has no page for it.
pub fn has_storage_access() -> bool {
    all_files_access() || media_permissions().iter().all(|p| permission_granted(p))
}

fn all_files_access() -> bool {
    sdk_int() >= 30
        && with_env(|env, _| env.call_static_method("android/os/Environment", "isExternalStorageManager", "()Z", &[])?.z())
            .unwrap_or(false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VideoAccess { Denied, Selected, Full }

const VIDEO: &str = "android.permission.READ_MEDIA_VIDEO";
const SELECTED: &str = "android.permission.READ_MEDIA_VISUAL_USER_SELECTED";

pub fn video_access() -> VideoAccess {
    if all_files_access() || permission_granted(if sdk_int() >= 33 { VIDEO } else { "android.permission.READ_EXTERNAL_STORAGE" }) {
        VideoAccess::Full
    } else if sdk_int() >= 34 && permission_granted(SELECTED) {
        VideoAccess::Selected
    } else {
        VideoAccess::Denied
    }
}

pub fn request_video_access() {
    on_main_thread(|| {
        let perms: &[&str] = match sdk_int() {
            34.. => &[VIDEO, SELECTED],
            33 => &[VIDEO],
            _ => &["android.permission.READ_EXTERNAL_STORAGE"],
        };
        request_permissions(perms, 8);
    });
}

pub fn video_settings() {
    open_settings("android.settings.APPLICATION_DETAILS_SETTINGS", true);
}

/// Used only from the library worker. Keep the Java cursor local to this
/// session and release it even when the user closes the browser mid-query.
pub struct VideoSource(GlobalRef);

impl VideoSource {
    pub fn open() -> Option<Self> {
        with_env(|env, activity| {
            let loader = env.call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
            let name = env.new_string("org.resumo.app.VideoCatalog")?;
            let class = env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?.l()?;
            let object = env.new_object(jni::objects::JClass::from(class), "(Landroid/content/Context;)V", &[JValue::Object(activity)])?;
            Ok(Self(env.new_global_ref(object)?))
        })
    }

    pub fn page(&self) -> Result<Option<String>, ()> {
        with_env(|env, _| {
            let row = env.call_method(self.0.as_obj(), "nextPage", "()Ljava/lang/String;", &[])?.l()?;
            if row.is_null() { return Ok(None); }
            let row = JString::from(row);
            let text = env.get_string(&row)?.to_string_lossy().into_owned();
            Ok(Some(text))
        }).ok_or(())
    }

    pub fn preview(&self, id: i64) -> Option<Vec<u8>> {
        with_env(|env, _| {
            let data = env.call_method(self.0.as_obj(), "preview", "(J)[B", &[JValue::Long(id)])?.l()?;
            if data.is_null() { return Ok(None); }
            Ok(Some(env.convert_byte_array(jni::objects::JByteArray::from(data))?))
        }).flatten().filter(|data| data.len() == 160 * 96 * 3)
    }
}

impl Drop for VideoSource {
    fn drop(&mut self) {
        with_env(|env, _| {
            env.call_method(self.0.as_obj(), "close", "()V", &[])?;
            Ok(())
        });
    }
}

/// The runtime permissions that give access to videos and music.
fn media_permissions() -> &'static [&'static str] {
    if sdk_int() >= 33 {
        &["android.permission.READ_MEDIA_VIDEO", "android.permission.READ_MEDIA_AUDIO"]
    } else {
        &["android.permission.READ_EXTERNAL_STORAGE"]
    }
}

fn permission_granted(name: &str) -> bool {
    with_env(|env, activity| {
        let perm = env.new_string(name)?;
        let r = env.call_method(activity, "checkSelfPermission", "(Ljava/lang/String;)I", &[JValue::Object(&perm)])?;
        Ok(r.i()? == 0)
    })
    .unwrap_or(false)
}

/// Starts the settings screen for `action` (with `package:` data when
/// `for_app`), if this device has one.
fn open_settings(action: &str, for_app: bool) -> bool {
    with_env(|env, activity| {
        let action = env.new_string(action)?;
        let intent = env.new_object("android/content/Intent", "(Ljava/lang/String;)V", &[JValue::Object(&action)])?;
        if for_app {
            let pkg = env.call_method(activity, "getPackageName", "()Ljava/lang/String;", &[])?.l()?;
            let pkg = env.get_string(&JString::from(pkg))?.to_string_lossy().into_owned();
            let uri_str = env.new_string(format!("package:{pkg}"))?;
            let uri = env
                .call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&uri_str)])?
                .l()?;
            env.call_method(&intent, "setData", "(Landroid/net/Uri;)Landroid/content/Intent;", &[JValue::Object(&uri)])?;
        }
        let pm = env.call_method(activity, "getPackageManager", "()Landroid/content/pm/PackageManager;", &[])?.l()?;
        let target = env
            .call_method(&intent, "resolveActivity", "(Landroid/content/pm/PackageManager;)Landroid/content/ComponentName;", &[JValue::Object(&pm)])?
            .l()?;
        if target.is_null() {
            return Ok(false);
        }
        env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
        Ok(true)
    })
    .unwrap_or(false)
}

/// Asks for storage access: the "All files access" settings page on
/// Android 11+ where the device has it, otherwise the permission dialog for
/// videos and music.
pub fn request_storage_access() {
    // The first time, the "All files access" page; if that didn't give
    // access (or the phone has no such page), the permission dialog next time.
    static TRIED_SETTINGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if sdk_int() >= 30
        && !TRIED_SETTINGS.swap(true, std::sync::atomic::Ordering::Relaxed)
        && (open_settings("android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION", true)
            || open_settings("android.settings.MANAGE_ALL_FILES_ACCESS_PERMISSION", false))
    {
        return;
    }
    request_permissions(media_permissions(), 1);
}

fn request_permissions(perms: &[&str], code: i32) {
    with_env(|env, activity| {
        let arr = env.new_object_array(perms.len() as i32, "java/lang/String", JObject::null())?;
        for (i, p) in perms.iter().enumerate() {
            let s = env.new_string(p)?;
            env.set_object_array_element(&arr, i as i32, s)?;
        }
        env.call_method(activity, "requestPermissions", "([Ljava/lang/String;I)V", &[JValue::Object(&arr), JValue::Int(code)])?;
        Ok(())
    });
}

/// Keeps the screen on while video plays. A screen wake lock is used rather
/// than the window flag: the NativeActivity glue's window-flag call blocks
/// when made from inside a frame.
pub fn set_keep_screen_on(on: bool) {
    static LOCK: std::sync::Mutex<Option<GlobalRef>> = std::sync::Mutex::new(None);
    const SCREEN_BRIGHT_WAKE_LOCK: i32 = 0x0000_000a;
    const ON_AFTER_RELEASE: i32 = 0x2000_0000;
    let mut slot = LOCK.lock().unwrap();
    if slot.is_none() {
        *slot = with_env(|env, activity| {
            let name = env.new_string("power")?;
            let pm = env
                .call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?
                .l()?;
            let tag = env.new_string("resumo:playback")?;
            let lock = env
                .call_method(
                    &pm,
                    "newWakeLock",
                    "(ILjava/lang/String;)Landroid/os/PowerManager$WakeLock;",
                    &[JValue::Int(SCREEN_BRIGHT_WAKE_LOCK | ON_AFTER_RELEASE), JValue::Object(&tag)],
                )?
                .l()?;
            env.call_method(&lock, "setReferenceCounted", "(Z)V", &[JValue::Bool(0)])?;
            env.new_global_ref(lock)
        });
    }
    let Some(lock) = slot.as_ref() else { return };
    with_env(|env, _| {
        env.call_method(lock.as_obj(), if on { "acquire" } else { "release" }, "()V", &[])?;
        Ok(())
    });
}

/// The window's brightness from 0 to 1: what a swipe set, or else the
/// system's brightness setting.
pub fn brightness() -> f32 {
    if BRIGHTNESS_SET.load(Ordering::SeqCst) {
        return f32::from_bits(BRIGHTNESS.load(Ordering::SeqCst));
    }
    with_env(|env, activity| {
        let resolver = env.call_method(activity, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
        let name = env.new_string("screen_brightness")?;
        let v = env
            .call_static_method(
                "android/provider/Settings$System",
                "getInt",
                "(Landroid/content/ContentResolver;Ljava/lang/String;I)I",
                &[JValue::Object(&resolver), JValue::Object(&name), JValue::Int(128)],
            )?
            .i()?;
        Ok((v as f32 / 255.0).clamp(0.0, 1.0))
    })
    .unwrap_or(0.5)
}

static BRIGHTNESS: AtomicU32 = AtomicU32::new(0);
static BRIGHTNESS_SET: AtomicBool = AtomicBool::new(false);
static BRIGHTNESS_QUEUED: AtomicBool = AtomicBool::new(false);

/// Sets this window's brightness (the system setting is left alone, so it
/// only lasts while the player is on screen). Window attributes can only be
/// changed on Android's UI thread; while one change waits there, newer
/// values just replace it.
pub fn set_brightness(v: f32) {
    BRIGHTNESS.store(v.clamp(0.01, 1.0).to_bits(), Ordering::SeqCst);
    BRIGHTNESS_SET.store(true, Ordering::SeqCst);
    if BRIGHTNESS_QUEUED.swap(true, Ordering::SeqCst) {
        return;
    }
    app().run_on_java_main_thread(Box::new(|| {
        BRIGHTNESS_QUEUED.store(false, Ordering::SeqCst);
        let v = f32::from_bits(BRIGHTNESS.load(Ordering::SeqCst));
        with_env(|env, activity| {
            let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
            let attrs = env.call_method(&window, "getAttributes", "()Landroid/view/WindowManager$LayoutParams;", &[])?.l()?;
            env.set_field(&attrs, "screenBrightness", "F", JValue::Float(v))?;
            env.call_method(&window, "setAttributes", "(Landroid/view/WindowManager$LayoutParams;)V", &[JValue::Object(&attrs)])?;
            Ok(())
        });
    }));
}

/// Lets the window cover the camera cutout too (Android 9+), so the video
/// reaches the screen's edge around the camera instead of stopping short of
/// it with a black strip. The app keeps its controls out of the cutout, see
/// [`safe_insets`].
fn use_cutout_area() {
    if sdk_int() < 28 {
        return;
    }
    app().run_on_java_main_thread(Box::new(|| {
        with_env(|env, activity| {
            let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
            let attrs = env.call_method(&window, "getAttributes", "()Landroid/view/WindowManager$LayoutParams;", &[])?.l()?;
            // LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS (Android 11+), else SHORT_EDGES.
            let mode = if sdk_int() >= 30 { 3 } else { 1 };
            env.set_field(&attrs, "layoutInDisplayCutoutMode", "I", JValue::Int(mode))?;
            env.call_method(&window, "setAttributes", "(Landroid/view/WindowManager$LayoutParams;)V", &[JValue::Object(&attrs)])?;
            Ok(())
        });
    }));
}

/// How far the camera cutout, and system bars that stay over the window (the
/// taskbar of foldables and tablets), reach into the window from each edge,
/// in pixels: left, top, right, bottom. Kept up to date by [`refresh_insets`].
static INSETS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static INSETS_QUEUED: AtomicBool = AtomicBool::new(false);

pub fn safe_insets() -> [f32; 4] {
    INSETS.each_ref().map(|v| v.load(Ordering::Relaxed) as f32)
}

/// Re-reads the insets (the cutout moves when the screen turns, the taskbar
/// comes and goes). The window's insets are read on Android's UI thread.
pub fn refresh_insets() {
    if sdk_int() < 28 || INSETS_QUEUED.swap(true, Ordering::SeqCst) {
        return;
    }
    app().run_on_java_main_thread(Box::new(|| {
        INSETS_QUEUED.store(false, Ordering::SeqCst);
        let insets = with_env(|env, activity| {
            let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
            let decor = env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
            let insets = env.call_method(&decor, "getRootWindowInsets", "()Landroid/view/WindowInsets;", &[])?.l()?;
            let mut out = [0; 4];
            if insets.is_null() {
                return Ok(out);
            }
            let cutout = env.call_method(&insets, "getDisplayCutout", "()Landroid/view/DisplayCutout;", &[])?.l()?;
            if !cutout.is_null() {
                for (v, name) in out.iter_mut().zip(["getSafeInsetLeft", "getSafeInsetTop", "getSafeInsetRight", "getSafeInsetBottom"]) {
                    *v = env.call_method(&cutout, name, "()I", &[])?.i()?.max(0) as u32;
                }
            }
            // Bars on screen right now (hidden ones count as nothing).
            if sdk_int() >= 30 {
                let ty = |env: &mut JNIEnv, name: &str| env.call_static_method("android/view/WindowInsets$Type", name, "()I", &[])?.i();
                let types = ty(env, "systemBars")? | ty(env, "tappableElement")?;
                let bars = env.call_method(&insets, "getInsets", "(I)Landroid/graphics/Insets;", &[JValue::Int(types)])?.l()?;
                for (v, name) in out.iter_mut().zip(["left", "top", "right", "bottom"]) {
                    *v = (*v).max(env.get_field(&bars, name, "I")?.i()?.max(0) as u32);
                }
            }
            Ok(out)
        });
        if let Some(insets) = insets {
            for (slot, v) in INSETS.iter().zip(insets) {
                slot.store(v, Ordering::Relaxed);
            }
        }
    }));
}

/// Holds Wi-Fi multicast on while the network is being browsed: UPnP and
/// mDNS discovery rely on it, and many phones filter it out otherwise.
pub fn set_multicast(on: bool) {
    static LOCK: std::sync::Mutex<Option<GlobalRef>> = std::sync::Mutex::new(None);
    let mut slot = LOCK.lock().unwrap();
    if slot.is_none() {
        *slot = with_env(|env, activity| {
            let ctx = env.call_method(activity, "getApplicationContext", "()Landroid/content/Context;", &[])?.l()?;
            let name = env.new_string("wifi")?;
            let wm = env
                .call_method(&ctx, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?
                .l()?;
            let tag = env.new_string("resumo:discovery")?;
            let lock = env
                .call_method(
                    &wm,
                    "createMulticastLock",
                    "(Ljava/lang/String;)Landroid/net/wifi/WifiManager$MulticastLock;",
                    &[JValue::Object(&tag)],
                )?
                .l()?;
            env.call_method(&lock, "setReferenceCounted", "(Z)V", &[JValue::Bool(0)])?;
            env.new_global_ref(lock)
        });
    }
    let Some(lock) = slot.as_ref() else { return };
    with_env(|env, _| {
        env.call_method(lock.as_obj(), if on { "acquire" } else { "release" }, "()V", &[])?;
        Ok(())
    });
}

/// For landscape video, turns the screen sideways while in fullscreen.
/// (The status bar is always hidden by the app's theme.)
pub fn set_fullscreen(on: bool, landscape_video: bool) {
    let orientation =
        if on && landscape_video { SCREEN_ORIENTATION_SENSOR_LANDSCAPE } else { SCREEN_ORIENTATION_UNSPECIFIED };
    with_env(|env, activity| {
        env.call_method(activity, "setRequestedOrientation", "(I)V", &[JValue::Int(orientation)])?;
        Ok(())
    });
}

/// Picture-in-picture: the player as a small window over other apps.
/// Android 8+ (and the user can turn it off for the app in settings).
pub fn pip_supported() -> bool {
    sdk_int() >= 26
}

fn pip_params<'a>(
    env: &mut JNIEnv<'a>,
    aspect: Option<(i32, i32)>,
    auto_enter: bool,
    playing: bool,
) -> jni::errors::Result<JObject<'a>> {
    const BUILDER: &str = "Landroid/app/PictureInPictureParams$Builder;";
    let builder = env.new_object("android/app/PictureInPictureParams$Builder", "()V", &[])?;
    if let Some((w, h)) = aspect {
        let ratio = env.new_object("android/util/Rational", "(II)V", &[JValue::Int(w), JValue::Int(h)])?;
        env.call_method(&builder, "setAspectRatio", format!("(Landroid/util/Rational;){BUILDER}"), &[JValue::Object(&ratio)])?;
    }
    if sdk_int() >= 31 {
        env.call_method(&builder, "setAutoEnterEnabled", format!("(Z){BUILDER}"), &[JValue::Bool(auto_enter as u8)])?;
    }
    if let Some(action) = pip_play_pause_action(env, playing)? {
        let list = env.new_object("java/util/ArrayList", "()V", &[])?;
        env.call_method(&list, "add", "(Ljava/lang/Object;)Z", &[JValue::Object(&action)])?;
        env.call_method(&builder, "setActions", format!("(Ljava/util/List;){BUILDER}"), &[JValue::Object(&list)])?;
    }
    env.call_method(&builder, "build", "()Landroid/app/PictureInPictureParams;", &[])?.l()
}

/// Broadcast sent by the pause/play button on the small window.
const PIP_ACTION: &str = "org.resumo.app.beta.PIP_PLAY_PAUSE";

/// What receives [`PIP_ACTION`], and the intent the button sends.
struct PipButton {
    receiver: GlobalRef,
    intent: GlobalRef,
}

static PIP_BUTTON: std::sync::Mutex<Option<PipButton>> = std::sync::Mutex::new(None);

/// The small window's pause/play button. Android delivers its press as a
/// broadcast, which normally takes a Java `BroadcastReceiver` subclass. With
/// no Java here, a stock framework receiver (`AppWidgetProvider`, which
/// ignores unknown broadcasts) is registered instead: Android attaches each
/// broadcast it delivers to the receiver as its "pending result", and
/// [`pip_button_pressed`] notices a new one appearing.
fn pip_play_pause_action<'a>(env: &mut JNIEnv<'a>, playing: bool) -> jni::errors::Result<Option<JObject<'a>>> {
    let mut slot = PIP_BUTTON.lock().unwrap();
    if slot.is_none() {
        let activity = unsafe { JObject::from_raw(app().activity_as_ptr() as jni::sys::jobject) };
        let ctx = env.call_method(&activity, "getApplicationContext", "()Landroid/content/Context;", &[])?.l()?;
        let receiver = env.new_object("android/appwidget/AppWidgetProvider", "()V", &[])?;
        let action = env.new_string(PIP_ACTION)?;
        let filter = env.new_object("android/content/IntentFilter", "(Ljava/lang/String;)V", &[JValue::Object(&action)])?;
        // RECEIVER_NOT_EXPORTED (Android 13+): only this app (the button's
        // intent is sent on its behalf) may trigger it.
        let flags = if sdk_int() >= 33 { 4 } else { 0 };
        env.call_method(
            &ctx,
            "registerReceiver",
            "(Landroid/content/BroadcastReceiver;Landroid/content/IntentFilter;I)Landroid/content/Intent;",
            &[JValue::Object(&receiver), JValue::Object(&filter), JValue::Int(flags)],
        )?;
        let intent = env.new_object("android/content/Intent", "(Ljava/lang/String;)V", &[JValue::Object(&action)])?;
        let package = env.call_method(&ctx, "getPackageName", "()Ljava/lang/String;", &[])?.l()?;
        env.call_method(&intent, "setPackage", "(Ljava/lang/String;)Landroid/content/Intent;", &[JValue::Object(&package)])?;
        const FLAG_IMMUTABLE: i32 = 1 << 26;
        const FLAG_UPDATE_CURRENT: i32 = 1 << 27;
        let pending = env
            .call_static_method(
                "android/app/PendingIntent",
                "getBroadcast",
                "(Landroid/content/Context;ILandroid/content/Intent;I)Landroid/app/PendingIntent;",
                &[JValue::Object(&ctx), JValue::Int(0), JValue::Object(&intent), JValue::Int(FLAG_IMMUTABLE | FLAG_UPDATE_CURRENT)],
            )?
            .l()?;
        *slot = Some(PipButton { receiver: env.new_global_ref(receiver)?, intent: env.new_global_ref(pending)? });
    }
    let Some(button) = slot.as_ref() else { return Ok(None) };
    let (drawable, label) = if playing { ("ic_media_pause", "Пауза") } else { ("ic_media_play", "Воспроизвести") };
    let res = env.get_static_field("android/R$drawable", drawable, "I")?.i()?;
    let system = env.new_string("android")?;
    let icon = env
        .call_static_method(
            "android/graphics/drawable/Icon",
            "createWithResource",
            "(Ljava/lang/String;I)Landroid/graphics/drawable/Icon;",
            &[JValue::Object(&system), JValue::Int(res)],
        )?
        .l()?;
    let label = env.new_string(label)?;
    let action = env.new_object(
        "android/app/RemoteAction",
        "(Landroid/graphics/drawable/Icon;Ljava/lang/CharSequence;Ljava/lang/CharSequence;Landroid/app/PendingIntent;)V",
        &[JValue::Object(&icon), JValue::Object(&label), JValue::Object(&label), JValue::Object(button.intent.as_obj())],
    )?;
    Ok(Some(action))
}

/// Whether the small window's pause/play button was pressed since the last call.
pub fn pip_button_pressed() -> bool {
    let slot = PIP_BUTTON.lock().unwrap();
    let Some(button) = slot.as_ref() else { return false };
    with_env(|env, _| {
        // Null until a broadcast arrives; each broadcast brings a fresh, empty
        // bundle, which gets marked here once seen.
        let extras = env
            .call_method(button.receiver.as_obj(), "getResultExtras", "(Z)Landroid/os/Bundle;", &[JValue::Bool(1)])?
            .l()?;
        if extras.is_null() {
            return Ok(false);
        }
        let key = env.new_string("resumo.seen")?;
        let seen = env.call_method(&extras, "containsKey", "(Ljava/lang/String;)Z", &[JValue::Object(&key)])?.z()?;
        if !seen {
            env.call_method(&extras, "putBoolean", "(Ljava/lang/String;Z)V", &[JValue::Object(&key), JValue::Bool(1)])?;
        }
        Ok(!seen)
    })
    .unwrap_or(false)
}

/// While a video plays, lets Android 12+ shrink the player into a small
/// window by itself when the user goes Home (older versions only do it on
/// "Back", see [`enter_pip`]). `aspect` is the video's shape as w:h;
/// `playing` picks the window's button (pause or play).
pub fn set_auto_pip(aspect: Option<(i32, i32)>, on: bool, playing: bool) {
    if !pip_supported() {
        return;
    }
    app().run_on_java_main_thread(Box::new(move || {
        with_env(|env, activity| {
            let params = pip_params(env, aspect, on, playing)?;
            env.call_method(activity, "setPictureInPictureParams", "(Landroid/app/PictureInPictureParams;)V", &[JValue::Object(&params)])?;
            Ok(())
        });
    }));
}

/// Shrinks the player into a small window now, or, where that is off or
/// unsupported, sends it to the background like Home.
pub fn enter_pip(aspect: Option<(i32, i32)>, playing: bool) {
    if !pip_supported() {
        move_to_back();
        return;
    }
    app().run_on_java_main_thread(Box::new(move || {
        let entered = with_env(|env, activity| {
            let params = pip_params(env, aspect, false, playing)?;
            env.call_method(activity, "enterPictureInPictureMode", "(Landroid/app/PictureInPictureParams;)Z", &[JValue::Object(&params)])?.z()
        });
        if entered != Some(true) {
            move_to_back();
        }
    }));
}

pub fn in_pip() -> bool {
    pip_supported()
        && with_env(|env, activity| env.call_method(activity, "isInPictureInPictureMode", "()Z", &[])?.z()).unwrap_or(false)
}

/// "Back" on the main screen: send the app to the background like Home does.
/// (Finishing the activity would end the process's only event loop.)
pub fn move_to_back() {
    with_env(|env, activity| {
        env.call_method(activity, "moveTaskToBack", "(Z)Z", &[JValue::Bool(1)])?;
        Ok(())
    });
}

/// One HTTP(S) request through Android's own client (`HttpURLConnection`),
/// with the system's certificates and proxy: the status and the body as
/// text. Blocks, so not for the UI thread.
pub fn http_request(post: bool, url: &str, headers: &[(&str, &str)], body: Option<&str>) -> Result<(u16, String), String> {
    const TIMEOUT_MS: i32 = 10_000;
    const MAX_BODY: usize = 4 << 20;
    with_env(|env, _| {
        let spec = env.new_string(url)?;
        let url = env.new_object("java/net/URL", "(Ljava/lang/String;)V", &[JValue::Object(&spec)])?;
        let conn = env.call_method(&url, "openConnection", "()Ljava/net/URLConnection;", &[])?.l()?;
        env.call_method(&conn, "setConnectTimeout", "(I)V", &[JValue::Int(TIMEOUT_MS)])?;
        env.call_method(&conn, "setReadTimeout", "(I)V", &[JValue::Int(TIMEOUT_MS)])?;
        for (name, value) in headers {
            let (name, value) = (env.new_string(name)?, env.new_string(value)?);
            let args = [JValue::Object(&name), JValue::Object(&value)];
            env.call_method(&conn, "setRequestProperty", "(Ljava/lang/String;Ljava/lang/String;)V", &args)?;
        }
        if post {
            let method = env.new_string("POST")?;
            env.call_method(&conn, "setRequestMethod", "(Ljava/lang/String;)V", &[JValue::Object(&method)])?;
            env.call_method(&conn, "setDoOutput", "(Z)V", &[JValue::Bool(1)])?;
            let bytes = env.byte_array_from_slice(body.unwrap_or_default().as_bytes())?;
            let out = env.call_method(&conn, "getOutputStream", "()Ljava/io/OutputStream;", &[])?.l()?;
            env.call_method(&out, "write", "([B)V", &[JValue::Object(&bytes)])?;
            env.call_method(&out, "close", "()V", &[])?;
        }
        let status = env.call_method(&conn, "getResponseCode", "()I", &[])?.i()?;
        // The body of an error answer is a stream of its own.
        let getter = if status >= 400 { "getErrorStream" } else { "getInputStream" };
        let stream = env.call_method(&conn, getter, "()Ljava/io/InputStream;", &[])?.l()?;
        let mut text = Vec::new();
        if !stream.is_null() {
            let buffer = env.new_byte_array(16 * 1024)?;
            while text.len() < MAX_BODY {
                let n = env.call_method(&stream, "read", "([B)I", &[JValue::Object(&buffer)])?.i()?;
                if n < 0 {
                    break;
                }
                let mut chunk = vec![0i8; n as usize];
                env.get_byte_array_region(&buffer, 0, &mut chunk)?;
                text.extend(chunk.into_iter().map(|b| b as u8));
            }
            env.call_method(&stream, "close", "()V", &[])?;
        }
        env.call_method(&conn, "disconnect", "()V", &[])?;
        Ok((status as u16, String::from_utf8_lossy(&text).into_owned()))
    })
    .ok_or_else(|| "нет соединения".to_owned())
}

/// An encrypted connection made by Android's own TLS (`SSLSocket`), with
/// the system's certificates. Closed when dropped.
pub struct TlsSocket {
    socket: GlobalRef,
    input: GlobalRef,
    output: GlobalRef,
    /// A Java byte array the reads and writes go through.
    buffer: GlobalRef,
}

const TLS_BUFFER: usize = 8 * 1024;

/// Opens an encrypted connection to `host`; a read that gets nothing for
/// `read_timeout` fails with `TimedOut`. Blocks, so not for the UI thread.
pub fn tls_connect(host: &str, port: u16, read_timeout: Duration) -> Result<TlsSocket, String> {
    const CONNECT_MS: i32 = 10_000;
    with_env(|env, _| {
        let factory = env
            .call_static_method("javax/net/ssl/SSLSocketFactory", "getDefault", "()Ljavax/net/SocketFactory;", &[])?
            .l()?;
        // A plain connection first, so that connecting has a time limit; TLS
        // goes over it, told the host's name for the handshake and the check.
        let plain = env.new_object("java/net/Socket", "()V", &[])?;
        let name = env.new_string(host)?;
        let address = env.new_object(
            "java/net/InetSocketAddress",
            "(Ljava/lang/String;I)V",
            &[JValue::Object(&name), JValue::Int(i32::from(port))],
        )?;
        let connect = [JValue::Object(&address), JValue::Int(CONNECT_MS)];
        env.call_method(&plain, "connect", "(Ljava/net/SocketAddress;I)V", &connect)?;
        env.call_method(&plain, "setSoTimeout", "(I)V", &[JValue::Int(CONNECT_MS)])?;
        let over = [JValue::Object(&plain), JValue::Object(&name), JValue::Int(i32::from(port)), JValue::Bool(1)];
        let socket = env
            .call_method(&factory, "createSocket", "(Ljava/net/Socket;Ljava/lang/String;IZ)Ljava/net/Socket;", &over)?
            .l()?;
        // An SSLSocket checks the certificate's chain but not whose it is,
        // unless told to: without this any valid certificate would pass.
        let params = env.call_method(&socket, "getSSLParameters", "()Ljavax/net/ssl/SSLParameters;", &[])?.l()?;
        let https = env.new_string("HTTPS")?;
        env.call_method(&params, "setEndpointIdentificationAlgorithm", "(Ljava/lang/String;)V", &[JValue::Object(&https)])?;
        env.call_method(&socket, "setSSLParameters", "(Ljavax/net/ssl/SSLParameters;)V", &[JValue::Object(&params)])?;
        env.call_method(&socket, "startHandshake", "()V", &[])?;
        let wait = read_timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
        env.call_method(&socket, "setSoTimeout", "(I)V", &[JValue::Int(wait)])?;
        let input = env.call_method(&socket, "getInputStream", "()Ljava/io/InputStream;", &[])?.l()?;
        let output = env.call_method(&socket, "getOutputStream", "()Ljava/io/OutputStream;", &[])?.l()?;
        let buffer = env.new_byte_array(TLS_BUFFER as i32)?;
        Ok(TlsSocket {
            socket: env.new_global_ref(socket)?,
            input: env.new_global_ref(input)?,
            output: env.new_global_ref(output)?,
            buffer: env.new_global_ref(buffer)?,
        })
    })
    .ok_or_else(|| "нет соединения".to_owned())
}

impl TlsSocket {
    /// Runs `f` with a JNI env; a Java exception becomes an error: `TimedOut`
    /// for a read that waited its time out, `Other` for the rest.
    fn java<R>(&self, f: impl FnOnce(&mut JNIEnv) -> jni::errors::Result<R>) -> std::io::Result<R> {
        use std::io::{Error, ErrorKind};
        let vm = vm();
        let mut env = vm.attach_current_thread_permanently().map_err(Error::other)?;
        let result = env.with_local_frame(8, |env| f(env));
        if env.exception_check().unwrap_or(false) {
            let timed_out = env
                .exception_occurred()
                .and_then(|thrown| {
                    env.exception_clear()?;
                    env.is_instance_of(&thrown, "java/net/SocketTimeoutException")
                })
                .unwrap_or(false);
            let _ = env.exception_clear();
            return Err(if timed_out { ErrorKind::TimedOut.into() } else { Error::other("соединение прервано") });
        }
        result.map_err(Error::other)
    }
}

impl std::io::Read for TlsSocket {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let wanted = buf.len().min(TLS_BUFFER);
        if wanted == 0 {
            return Ok(0);
        }
        let mut chunk = vec![0i8; wanted];
        let n = self.java(|env| {
            let args = [JValue::Object(self.buffer.as_obj()), JValue::Int(0), JValue::Int(wanted as i32)];
            let n = env.call_method(self.input.as_obj(), "read", "([BII)I", &args)?.i()?;
            if n > 0 {
                // SAFETY: `buffer` is the byte array made in `tls_connect`; the
                // wrapper only borrows the reference and never frees it.
                let array = unsafe { jni::objects::JByteArray::from_raw(self.buffer.as_obj().as_raw()) };
                env.get_byte_array_region(&array, 0, &mut chunk[..n as usize])?;
            }
            Ok(n)
        })?;
        // -1 is the end of the stream.
        let n = n.max(0) as usize;
        buf[..n].iter_mut().zip(&chunk).for_each(|(to, from)| *to = *from as u8);
        Ok(n)
    }
}

impl std::io::Write for TlsSocket {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = buf.len().min(TLS_BUFFER);
        let chunk: Vec<i8> = buf[..n].iter().map(|&b| b as i8).collect();
        self.java(|env| {
            // SAFETY: as in `read`.
            let array = unsafe { jni::objects::JByteArray::from_raw(self.buffer.as_obj().as_raw()) };
            env.set_byte_array_region(&array, 0, &chunk)?;
            let args = [JValue::Object(self.buffer.as_obj()), JValue::Int(0), JValue::Int(n as i32)];
            env.call_method(self.output.as_obj(), "write", "([BII)V", &args)?;
            Ok(())
        })?;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.java(|env| env.call_method(self.output.as_obj(), "flush", "()V", &[]).map(|_| ()))
    }
}

impl Drop for TlsSocket {
    fn drop(&mut self) {
        let _ = self.java(|env| env.call_method(self.socket.as_obj(), "close", "()V", &[]).map(|_| ()));
    }
}

pub fn clipboard_text() -> Option<String> {
    with_env(|env, activity| {
        let name = env.new_string("clipboard")?;
        let cm = env
            .call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?
            .l()?;
        if cm.is_null() {
            return Ok(None);
        }
        let clip = env.call_method(&cm, "getPrimaryClip", "()Landroid/content/ClipData;", &[])?.l()?;
        if clip.is_null() {
            return Ok(None);
        }
        let item = env.call_method(&clip, "getItemAt", "(I)Landroid/content/ClipData$Item;", &[JValue::Int(0)])?.l()?;
        let text = env
            .call_method(&item, "coerceToText", "(Landroid/content/Context;)Ljava/lang/CharSequence;", &[JValue::Object(activity)])?
            .l()?;
        if text.is_null() {
            return Ok(None);
        }
        let s = env.call_method(&text, "toString", "()Ljava/lang/String;", &[])?.l()?;
        Ok(Some(env.get_string(&JString::from(s))?.to_string_lossy().into_owned()))
    })
    .flatten()
}

/// What the app was opened with ("Open with Resumo" in a file manager or a
/// browser): a local path when the file is reachable by path, otherwise an
/// `fd://` or network location libVLC can play directly.
pub fn intent_location() -> Option<(String, Option<std::os::fd::OwnedFd>)> {
    if !VIEW_PENDING.swap(false, Ordering::AcqRel) { return None; }
    with_env(|env, activity| {
        let uri = env.call_method(activity, "takeViewUri", "()Landroid/net/Uri;", &[])?.l()?;
        if uri.is_null() {
            return Ok(None);
        }
        let jstr = |env: &mut JNIEnv, o: JObject| -> jni::errors::Result<Option<String>> {
            if o.is_null() {
                return Ok(None);
            }
            Ok(Some(env.get_string(&JString::from(o))?.to_string_lossy().into_owned()))
        };
        let scheme = env.call_method(&uri, "getScheme", "()Ljava/lang/String;", &[])?.l()?;
        let scheme = jstr(env, scheme)?.unwrap_or_default();
        match scheme.as_str() {
            "file" => {
                let p = env.call_method(&uri, "getPath", "()Ljava/lang/String;", &[])?.l()?;
                Ok(jstr(env, p)?.map(|path| (path, None)))
            }
            "content" => {
                let resolver =
                    env.call_method(activity, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
                let mode = env.new_string("r")?;
                let pfd = env
                    .call_method(
                        &resolver,
                        "openFileDescriptor",
                        "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
                        &[JValue::Object(&uri), JValue::Object(&mode)],
                    )?
                    .l()?;
                if pfd.is_null() {
                    return Ok(None);
                }
                let fd = env.call_method(&pfd, "detachFd", "()I", &[])?.i()?;
                Ok(Some(fd_location(fd)))
            }
            _ => {
                let s = env.call_method(&uri, "toString", "()Ljava/lang/String;", &[])?.l()?;
                Ok(jstr(env, s)?.map(|url| (url, None)))
            }
        }
    })
    .flatten()
}

/// A plain path when the descriptor points at a file we can open by name
/// (keeps resume positions and the folder's subtitles working), else `fd://N`.
fn fd_location(fd: i32) -> (String, Option<std::os::fd::OwnedFd>) {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: ParcelFileDescriptor.detachFd transferred ownership to us.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if let Ok(target) = std::fs::read_link(format!("/proc/self/fd/{fd}")) {
        if target.is_absolute() && std::fs::File::open(&target).is_ok() {
            return (target.to_string_lossy().into_owned(), None);
        }
    }
    (format!("fd://{fd}"), Some(owned))
}

/// Places to start browsing from: internal storage, then SD cards and USB drives.
pub fn storage_roots() -> Vec<(String, PathBuf)> {
    let mut roots = vec![("Память телефона".to_owned(), PathBuf::from("/storage/emulated/0"))];
    if let Ok(rd) = std::fs::read_dir("/storage") {
        let mut extra: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                n != "emulated" && n != "self" && p.is_dir()
            })
            .collect();
        extra.sort();
        for p in extra {
            let n = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            roots.push((format!("Карта {n}"), p));
        }
    }
    roots
}

pub fn default_dir() -> PathBuf {
    let home = PathBuf::from("/storage/emulated/0");
    for sub in ["Movies", "Download"] {
        if has_media(&home.join(sub)) {
            return home.join(sub);
        }
    }
    home
}

fn has_media(dir: &Path) -> bool {
    std::fs::read_dir(dir).map(|rd| rd.flatten().next().is_some()).unwrap_or(false)
}

/// Whether the app is on screen (in front, or as a picture-in-picture window),
/// by the importance Android gives its process. A hidden app, or one behind
/// a switched-off screen, ranks lower.
fn app_visible() -> bool {
    const IMPORTANCE_VISIBLE: i32 = 200;
    with_env(|env, _| {
        let info = env.new_object("android/app/ActivityManager$RunningAppProcessInfo", "()V", &[])?;
        env.call_static_method(
            "android/app/ActivityManager",
            "getMyMemoryState",
            "(Landroid/app/ActivityManager$RunningAppProcessInfo;)V",
            &[JValue::Object(&info)],
        )?;
        Ok(env.get_field(&info, "importance", "I")?.i()? <= IMPORTANCE_VISIBLE)
    })
    .unwrap_or(false)
}

/// Pauses video when the app goes to the background. While the app is
/// hidden Android takes the window away and the UI stops running, so frames
/// that stop coming, and Android confirming the app is not on screen, mean
/// "hidden". Audio-only media keeps playing, like in music players, and so
/// does everything while the screen is off or locked (the sound goes on,
/// see `PlayerApp::background_tick`).
///
/// It also pauses when the picture-in-picture window is dragged away to
/// close it, like YouTube. Android does not say so directly: the app was in
/// the small window, its frames stop and it is in that mode no more. (The
/// playback service keeps the process "important", so the visibility check
/// alone would miss it.)
pub struct BackgroundGuard {
    shared: Arc<GuardState>,
    stop: std::sync::mpsc::Sender<()>,
    task: Option<std::thread::JoinHandle<()>>,
}

struct GuardState {
    start: Instant,
    last_frame_ms: AtomicU64,
    has_video: AtomicBool,
    /// In the picture-in-picture window as of the last frame.
    pip: AtomicBool,
    paused: AtomicBool,
}

impl GuardState {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

impl BackgroundGuard {
    pub fn new(pause: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(GuardState {
            start: Instant::now(),
            last_frame_ms: AtomicU64::new(0),
            has_video: AtomicBool::new(false),
            pip: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        });
        let s = shared.clone();
        let (stop, cancel) = std::sync::mpsc::channel();
        let task = std::thread::Builder::new()
            .name("background-guard".into())
            .spawn(move || while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                cancel.recv_timeout(Duration::from_millis(400))
            {
                let idle = s.now_ms().saturating_sub(s.last_frame_ms.load(Ordering::SeqCst));
                // Frames also stall for a moment while a network video opens, so
                // ask Android before pausing.
                if !s.has_video.load(Ordering::SeqCst) || s.paused.load(Ordering::SeqCst) {
                    continue;
                }
                // The small window was closed: sooner than the general case,
                // nothing else stops frames while it is shown.
                let pip_closed = idle > 800 && s.pip.load(Ordering::SeqCst) && !in_pip();
                if (pip_closed || (idle > 1500 && !app_visible())) && !screen_locked() {
                    s.paused.store(true, Ordering::SeqCst);
                    log::info!("app hidden (small window closed: {pip_closed}), pausing video");
                    pause();
                }
            })
            .ok();
        Self { shared, stop, task }
    }

    // Must run before MediaPlayer drops its native handle.
    pub fn shutdown(&mut self) {
        let _ = self.stop.send(());
        if let Some(task) = self.task.take() { let _ = task.join(); }
    }

    /// Call once per UI frame.
    pub fn tick(&self, video_playing: bool, pip: bool) {
        self.shared.last_frame_ms.store(self.shared.now_ms(), Ordering::SeqCst);
        self.shared.has_video.store(video_playing, Ordering::SeqCst);
        self.shared.pip.store(pip, Ordering::SeqCst);
        self.shared.paused.store(false, Ordering::SeqCst);
    }
}
