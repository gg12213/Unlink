//! Console output that never blocks the caller.
//!
//! A terminal can stop accepting output for as long as it likes (on Windows, selecting text in
//! the console window pauses every writer). The session loop prints status lines, so writing to
//! stdout directly would freeze the stream; instead lines go to a thread that does the writing,
//! and are dropped if it falls far behind.

use std::io::{self, Write};
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

#[derive(Debug)]
pub struct Detached {
    tx: Option<SyncSender<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Detached {
    pub fn new(mut sink: impl Write + Send + 'static) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8192);
        let (finished, done) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(bytes) = rx.recv() {
                if sink.write_all(&bytes).and_then(|()| sink.flush()).is_err() {
                    break;
                }
            }
            let _ = finished.send(());
        });
        Self { tx: Some(tx), done }
    }
}

impl Write for Detached {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(buf.to_vec());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        // Let pending lines out, but do not hang on a paused console.
        self.tx = None;
        let _ = self.done.recv_timeout(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    struct Sink {
        got: Arc<Mutex<Vec<u8>>>,
        gate: mpsc::Receiver<()>,
    }

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _ = self.gate.recv(); // blocks until the test releases it
            self.got.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_paused_console_does_not_block_writers_and_output_arrives_afterwards() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let (release, gate) = mpsc::channel();
        let mut out = Detached::new(Sink {
            got: Arc::clone(&got),
            gate,
        });
        let started = Instant::now();
        out.write_all(b"one\n").unwrap();
        out.write_all(b"two\n").unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        drop(release);
        drop(out);
        assert_eq!(got.lock().unwrap().as_slice(), b"one\ntwo\n");
    }
}
