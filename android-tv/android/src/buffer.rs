//! Cancellable read-ahead. File I/O never holds the consumer mutex.
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::sync::{Arc, Weak, Condvar, Mutex, MutexGuard};
use std::time::Instant;

const BLOCK: usize = 4 << 20;
const MAX: usize = 24; // 96 MiB, also used when the bitrate is unknown.

fn blocks(size: u64, ms: i64) -> usize {
    if ms <= 0 || size == 0 { return MAX; }
    match size.saturating_mul(8) / ms as u64 {
        0..=10_000 => 4,
        10_001..=25_000 => 8,
        25_001..=50_000 => 16,
        _ => MAX,
    }
}

#[derive(Default)]
pub struct Control(Mutex<Session>);
#[derive(Default)]
struct Session {
    stopped: bool,
    length: i64,
    streams: Vec<Weak<Shared>>,
}

impl Control {
    pub fn start(&self, input: impl Read + Seek + Send + 'static, size: u64) -> Option<Reader> {
        let mut session = self.0.lock().ok()?;
        if session.stopped { return None; }
        let state = State { target: blocks(size, session.length), ..Default::default() };
        let shared = Arc::new(Shared { size, state: Mutex::new(state), wake: Condvar::new() });
        session.streams.retain(|w| w.strong_count() > 0);
        session.streams.push(Arc::downgrade(&shared));
        let producer = shared.clone();
        std::thread::Builder::new().name("read-ahead".into()).spawn(move || fill(input, &producer)).ok()?;
        Some(Reader(shared))
    }

    pub fn set_length(&self, ms: i64) {
        let mut session = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if ms <= 0 || session.length == ms { return; }
        session.length = ms;
        for stream in session.streams.iter().filter_map(Weak::upgrade) {
            let mut s = stream.lock();
            s.target = blocks(stream.size, ms).max(s.floor);
            s.free.clear();
            stream.wake.notify_all();
        }
    }

    pub fn stop(&self) {
        let mut session = self.0.lock().unwrap_or_else(|e| e.into_inner());
        session.stopped = true;
        for stream in session.streams.iter().filter_map(Weak::upgrade) { stream.close(); }
    }
}

struct Shared {
    size: u64,
    state: Mutex<State>,
    wake: Condvar,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(|e| e.into_inner()) }
    fn close(&self) {
        self.lock().closed = true;
        self.wake.notify_all();
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<Vec<u8>>,
    free: Vec<Vec<u8>>,
    offset: usize,
    available: usize,
    start: u64,
    seek: Option<u64>,
    generation: u64,
    target: usize,
    floor: usize,
    end: bool,
    failed: bool,
    closed: bool,
}
impl State {
    fn consume(&mut self, n: usize) {
        self.available -= n;
        self.start += n as u64;
        self.offset += n;
        while self.queue.front().is_some_and(|b| self.offset >= b.len()) {
            let block = self.queue.pop_front().unwrap();
            self.offset -= block.len();
            if self.queue.len() + self.free.len() < self.target { self.free.push(block); }
        }
    }
}

fn fill(mut file: impl Read + Seek, shared: &Shared) {
    loop {
        let (generation, seek, spare) = {
            let mut s = shared.lock();
            while !s.closed && (s.end || s.failed || s.queue.len() >= s.target) {
                s = shared.wake.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.closed { return; }
            (s.generation, s.seek.take(), s.free.pop())
        };
        let mut buf = spare.unwrap_or_default();
        buf.resize(BLOCK, 0);
        let began = Instant::now();
        let result = (|| {
            if let Some(at) = seek { file.seek(SeekFrom::Start(at))?; }
            loop {
                match file.read(&mut buf) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    other => return other,
                }
            }
        })();
        let mut s = shared.lock();
        if s.closed { return; }
        if s.generation != generation { continue; }
        match result {
            Ok(0) => s.end = true,
            Ok(n) => {
                if began.elapsed().as_millis() >= 250 && s.queue.len() <= 1 {
                    s.floor = (s.target * 2).min(MAX);
                    s.target = s.floor;
                }
                buf.truncate(n);
                s.available += n;
                s.queue.push_back(buf);
            }
            Err(_) => s.failed = true,
        }
        // Includes failed seeks, EOF and read errors.
        shared.wake.notify_all();
    }
}

pub struct Reader(Arc<Shared>);
impl Reader {
    pub fn take_bytes(&mut self, out: &mut [u8]) -> Option<usize> {
        let mut s = self.0.lock();
        while !s.closed && !s.failed && !s.end && s.available == 0 && !out.is_empty() {
            s = self.0.wake.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        if s.closed || (s.failed && s.available == 0) { return None; }
        let mut done = 0;
        while done < out.len() && s.available > 0 {
            let src = &s.queue[0][s.offset..];
            let n = (out.len() - done).min(src.len());
            out[done..done+n].copy_from_slice(&src[..n]);
            done += n;
            s.consume(n);
        }
        self.0.wake.notify_one();
        Some(done)
    }

    pub fn jump(&mut self, to: u64) -> bool {
        let mut s = self.0.lock();
        if s.closed || to > self.0.size { return false; }
        if !s.failed && (s.start..=s.start + s.available as u64).contains(&to) {
            let n = (to - s.start) as usize;
            s.consume(n);
        } else {
            s.queue.clear();
            s.offset = 0;
            s.available = 0;
            s.start = to;
            s.seek = Some(to);
            s.generation += 1;
            s.end = false;
            s.failed = false;
        }
        self.0.wake.notify_all();
        true
    }
}
impl Drop for Reader {
    fn drop(&mut self) { self.0.close(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn sizes_and_jumps() {
        assert_eq!([0, 1, 2, 5, 10].map(|n| blocks(n * 1_000_000, 1000)), [24,4,8,16,24]);
        let c = Control::default();
        let mut r = c.start(Cursor::new(b"abcdef".to_vec()), 6).unwrap();
        c.set_length(5000);
        let mut b = [0; 2];
        assert_eq!(r.take_bytes(&mut b), Some(2));
        assert!(r.jump(4));
        assert_eq!(r.take_bytes(&mut b), Some(2));
        assert_eq!(&b, b"ef");
        assert_eq!(r.take_bytes(&mut b), Some(0));
        assert!(r.jump(1));
        assert_eq!(r.take_bytes(&mut b), Some(2));
        assert_eq!(&b, b"bc");
        c.stop();
        assert_eq!(r.take_bytes(&mut b), None);
        assert!(!r.jump(1));
    }

    #[test]
    fn failed_seek_wakes_reader() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> { Ok(0) }
        }
        impl Seek for Broken {
            fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> { Err(ErrorKind::Other.into()) }
        }
        let c = Control::default();
        let mut r = c.start(Broken, 20).unwrap();
        assert!(r.jump(10));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(r.take_bytes(&mut [0])).unwrap());
        let answer = rx.recv_timeout(std::time::Duration::from_secs(2));
        c.stop();
        assert_eq!(answer.unwrap(), None);
    }
}
