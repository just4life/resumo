//! A single ordered writer per profile. Pending changes stay in Store while
//! the previous batch is in flight. Explicit saves are durability barriers.
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender, Receiver};
type Batch = Vec<(u8, PathBuf, String)>;

fn write(batch: Batch) -> u8 {
    let mut failed = 0;
    for (flag, path, text) in batch {
        let tmp = path.with_extension("tmp");
        if path.parent().is_none_or(|p| std::fs::create_dir_all(p).is_err())
            || std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)).is_err()
        {
            failed |= flag;
        }
    }
    failed
}

#[derive(Default)]
pub struct Writer {
    channel: Option<(Sender<Batch>, Receiver<u8>)>,
    pending: u8,
}

impl Writer {
    pub fn ready(&mut self, wait: bool, dirty: &mut u8) -> bool {
        if self.pending == 0 { return true; }
        let (_, rx) = self.channel.as_ref().unwrap();
        let result = if wait { rx.recv().ok() } else {
            match rx.try_recv() {
                Ok(bits) => Some(bits),
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(_) => None,
            }
        };
        *dirty |= result.unwrap_or(self.pending);
        self.pending = 0;
        true
    }

    pub fn submit(&mut self, batch: Batch, background: bool) -> u8 {
        if !background { return write(batch); }
        if self.channel.is_none() {
            let (tx, inputs) = mpsc::channel();
            let (reply, rx) = mpsc::channel();
            if std::thread::Builder::new().name("profile-writer".into()).spawn(move || {
                for work in inputs {
                    if reply.send(write(work)).is_err() { break; }
                }
            }).is_err() { return write(batch); }
            self.channel = Some((tx, rx));
        }
        let bits = batch.iter().fold(0, |bits, item| bits | item.0);
        if let Err(err) = self.channel.as_ref().unwrap().0.send(batch) {
            self.channel = None;
            return write(err.0);
        }
        self.pending = bits;
        0
    }
}
