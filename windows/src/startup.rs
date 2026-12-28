//! The release binary runs without a console. Keep a short local trace so
//! startup errors are visible even before the first window can be painted.
#[cfg(windows)]
use std::io::Write;

#[cfg(windows)]
fn log_path() -> Option<std::path::PathBuf> {
    super::store::config_dir().map(|dir| dir.join("startup.log"))
}

#[cfg(windows)]
pub fn stage(message: &str) {
    if let Some(path) = log_path() {
        if let Ok(mut log) = std::fs::OpenOptions::new().append(true).create(true).open(path) {
            let _ = writeln!(log, "{message}");
        }
    }
}

#[cfg(not(windows))]
pub fn stage(_: &str) {}

#[cfg(windows)]
pub fn init() {
    if let Some(path) = log_path() {
        if let Some(dir) = path.parent() { let _ = std::fs::create_dir_all(dir); }
        let _ = std::fs::write(path, "Resumo Beta\n");
    }
    let main = std::thread::current().id();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        if std::thread::current().id() == main {
            let location = info.location().map(|p| p.to_string()).unwrap_or_default();
            report(&format!("Ошибка интерфейса. {location}"));
        }
    }));
}

#[cfg(windows)]
pub fn report(message: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: *mut std::ffi::c_void, text: *const u16, title: *const u16, flags: u32) -> i32;
    }
    stage(message);
    let text = format!("{message}\n\nЖурнал запуска — %APPDATA%\\Resumo Beta\\startup.log");
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
    unsafe {
        MessageBoxW(std::ptr::null_mut(), wide(&text).as_ptr(), wide("Resumo Beta").as_ptr(), 0x10);
    }
}
