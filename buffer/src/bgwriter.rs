//! Background writer (`bgwriter.c`): keeps clean victims ahead of the clock hand.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::manager::BufferPool;

/// Default sleep between rounds (`bgwriter_delay = 200ms`).
pub const DEFAULT_BGWRITER_DELAY: Duration = Duration::from_millis(200);

/// Default maximum pages cleaned per round (`bgwriter_lru_maxpages = 100`).
pub const DEFAULT_BGWRITER_LRU_MAXPAGES: usize = 100;

/// Handle to a running background-writer thread; stops and joins it on drop.
#[derive(Debug)]
pub struct BackgroundWriter {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl BackgroundWriter {
    /// Spawns a thread that runs [`BufferPool::bgwriter_lru_scan`] every `delay`.
    pub fn spawn(pool: Arc<BufferPool>, delay: Duration, lru_maxpages: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("lokey-bgwriter".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    // Write errors are retried next round; the dirty bit is preserved.
                    let _ = pool.bgwriter_lru_scan(lru_maxpages);
                    thread::park_timeout(delay);
                }
            })
            .expect("spawn bgwriter thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// Signals the thread to exit and waits for it.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for BackgroundWriter {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}
