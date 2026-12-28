//! Reads a local video ahead of libVLC. Android 11 passes USB drives and the
//! shared storage through a slow layer (FUSE) that can stall a read for a
//! moment; libVLC reads the file on the same thread that feeds the decoder,
//! so with a 4K film every stall is a freeze. Here a thread of its own reads
//! the file in big blocks into a large buffer, and libVLC takes from that
//! buffer (as a callbacks media, see [`crate::vlc::OpenStream`]).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[path = "buffer.rs"]
mod buffer;
pub use buffer::Control;
use crate::playlist;
use crate::vlc::{self, OpenStream, Stream};

/// Every VLC open gets independent stream state, under one stop signal.
pub fn open(path: PathBuf, control: Arc<Control>) -> OpenStream {
    Box::new(move || {
        let (file, used) = open_direct(&path)?;
        let size = file.metadata().ok()?.len();
        log::info!("reading {} ahead", used.display());
        let stream = control.start(file, size)?;
        Some((Box::new(stream) as Box<dyn Stream>, size))
    })
}

impl Stream for buffer::Reader {
    fn read(&mut self, out: &mut [u8]) -> Option<usize> { self.take_bytes(out) }
    fn seek(&mut self, to: u64) -> bool { self.jump(to) }
}

fn open_direct(path: &Path) -> Option<(File, PathBuf)> {
    let used = direct(path);
    Some((File::open(&used).ok()?, used))
}

/// The drive itself rather than its FUSE view, where the system lets the
/// app read it (`/storage/1234-ABCD/…` is `/mnt/media_rw/1234-ABCD/…`).
pub fn direct(path: &Path) -> PathBuf {
    let rest = path.strip_prefix("/storage").ok().filter(|rest| !rest.starts_with("emulated") && !rest.starts_with("self"));
    rest.map(|rest| Path::new("/mnt/media_rw").join(rest)).filter(|d| File::open(d).is_ok()).unwrap_or_else(|| path.to_owned())
}

/// Subtitle files next to `path` named like it, which libVLC can't look for
/// itself in a callbacks media.
pub fn subtitles_beside(path: &Path) -> Vec<String> {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) else { return Vec::new() };
    let stem = stem.to_lowercase();
    type Cache = (PathBuf, std::time::SystemTime, std::time::Instant, Vec<PathBuf>);
    static SUBS: std::sync::Mutex<Option<Cache>> = std::sync::Mutex::new(None);
    let modified = dir.metadata().and_then(|m| m.modified()).ok();
    let mut cache = SUBS.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = cache.as_ref().is_some_and(|(path, m, at, _)|
        path == dir && Some(*m) == modified && at.elapsed().as_secs() < 60);
    if !fresh {
        let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path())
            .filter(|p| playlist::has_extension(p, playlist::SUBTITLE_EXTENSIONS)).collect();
        paths.sort();
        *cache = Some((dir.into(), modified.unwrap_or(std::time::UNIX_EPOCH), std::time::Instant::now(), paths));
    }
    let found = &cache.as_ref().unwrap().3;
    found.iter().filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().starts_with(&stem))).map(|p| vlc::path_to_uri(p)).collect()
}
