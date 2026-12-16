//! End-to-end buffer pool tests over a real `$PGDATA` cluster and `MdStorageManager`.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use lokey_buffer::{
    BufferAccessStrategyType, BufferError, BufferPool, BufferTag, ReadBufferMode, WalFlusher,
};
use lokey_common::{FIRST_NORMAL_OID, ForkNumber, Lsn, POSTGRES_DB_OID, RelFileLocator};
use lokey_storage::{ClusterDataDir, MdStorageManager, Page, PgConfig};

struct TempPgData(PathBuf);

impl TempPgData {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lokey_bufmgr_test_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempPgData {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup(tag: &str) -> (TempPgData, Arc<MdStorageManager>, RelFileLocator) {
    let tmp = TempPgData::new(tag);
    let cfg = PgConfig {
        fsync: false,
        data_checksums: true,
        ..PgConfig::default()
    };
    let cluster = ClusterDataDir::initdb(&tmp.0, cfg).expect("initdb");
    let smgr = Arc::new(MdStorageManager::from_cluster(&cluster));
    let rel = RelFileLocator::new_in_db(POSTGRES_DB_OID, FIRST_NORMAL_OID);
    smgr.create_fork(rel, ForkNumber::Main)
        .expect("create fork");
    (tmp, smgr, rel)
}

/// Appends `n` heap pages whose first tuple is `"block-<n>"`.
fn populate(pool: &BufferPool, rel: RelFileLocator, n: u32) {
    for i in 0..n {
        let buf = pool
            .extend_buffer(rel, ForkNumber::Main, None)
            .expect("extend");
        assert_eq!(buf.block_number(), i);
        let mut page = buf.write();
        *page = Page::new_heap();
        page.add_item(format!("block-{i}").as_bytes())
            .expect("add item");
        page.mark_dirty();
    }
}

fn first_item(pool: &BufferPool, rel: RelFileLocator, block: u32) -> String {
    let buf = pool
        .read_buffer(rel, ForkNumber::Main, block)
        .expect("read");
    let page = buf.read();
    let item = page.get_item(1).expect("item").expect("present");
    String::from_utf8(item.to_vec()).expect("utf8")
}

fn resident(pool: &BufferPool, rel: RelFileLocator, block: u32) -> bool {
    pool.lookup(&BufferTag::new(rel, ForkNumber::Main, block))
        .is_some()
}

#[test]
fn hit_and_miss_accounting() {
    let (_tmp, smgr, rel) = setup("hitmiss");
    let pool = BufferPool::new(Arc::clone(&smgr), 16);
    populate(&pool, rel, 4);
    assert_eq!(pool.checkpoint().expect("checkpoint"), 4);

    let cold = BufferPool::new(smgr, 16);
    assert_eq!(first_item(&cold, rel, 2), "block-2");
    assert_eq!(first_item(&cold, rel, 2), "block-2");
    let s = cold.stats();
    assert_eq!((s.reads, s.hits, s.writes), (1, 1, 0));
}

#[test]
fn dirty_pages_survive_eviction_through_smgr() {
    let (_tmp, smgr, rel) = setup("evict");
    // 4 frames, 20 pages: every page gets evicted at least once.
    let pool = BufferPool::new(Arc::clone(&smgr), 4);
    populate(&pool, rel, 20);
    assert!(pool.stats().evictions >= 16);
    assert!(pool.stats().writes >= 16, "dirty victims are written back");

    for i in 0..20 {
        assert_eq!(first_item(&pool, rel, i), format!("block-{i}"));
    }
    assert_eq!(smgr.nblocks(rel, ForkNumber::Main).expect("nblocks"), 20);

    // A brand-new pool sees the same data purely from disk once everything is flushed.
    pool.checkpoint().expect("checkpoint");
    let fresh = BufferPool::new(smgr, 4);
    for i in (0..20).rev() {
        assert_eq!(first_item(&fresh, rel, i), format!("block-{i}"));
    }
}

#[test]
fn clock_sweep_keeps_frequently_used_page() {
    let (_tmp, smgr, rel) = setup("clock");
    let pool = BufferPool::new(Arc::clone(&smgr), 4);
    populate(&pool, rel, 12);
    pool.checkpoint().expect("checkpoint");

    let pool = BufferPool::new(smgr, 4);
    // Make block 0 hot: usage_count saturates at BM_MAX_USAGE_COUNT.
    for _ in 0..10 {
        drop(pool.read_buffer(rel, ForkNumber::Main, 0).expect("read"));
    }
    let id = pool
        .lookup(&BufferTag::new(rel, ForkNumber::Main, 0))
        .expect("resident");
    assert_eq!(
        pool.buffer_state(id).usage_count,
        lokey_buffer::BM_MAX_USAGE_COUNT
    );

    // Touch 6 cold pages once each through a 4-frame pool.
    for blk in 1..7 {
        drop(pool.read_buffer(rel, ForkNumber::Main, blk).expect("read"));
    }
    assert!(resident(&pool, rel, 0), "hot page got a second chance");
    assert!(!resident(&pool, rel, 1), "cold page was evicted");
}

#[test]
fn pinned_buffers_are_never_evicted() {
    let (_tmp, smgr, rel) = setup("pinned");
    let pool = BufferPool::new(Arc::clone(&smgr), 3);
    populate(&pool, rel, 5);

    let pins: Vec<_> = (0..3)
        .map(|b| pool.read_buffer(rel, ForkNumber::Main, b).expect("read"))
        .collect();
    assert!(matches!(
        pool.read_buffer(rel, ForkNumber::Main, 4),
        Err(BufferError::NoUnpinnedBuffers)
    ));
    for p in &pins {
        assert_eq!(pool.buffer_state(p.id()).refcount, 1);
    }
    let extra = pins[0].clone();
    assert_eq!(pool.buffer_state(extra.id()).refcount, 2);
    drop(extra);
    drop(pins);
    assert_eq!(first_item(&pool, rel, 4), "block-4");
}

#[test]
fn bulk_read_ring_protects_the_working_set() {
    let (_tmp, smgr, rel) = setup("ring");
    {
        let loader = BufferPool::new(Arc::clone(&smgr), 64);
        populate(&loader, rel, 200);
        loader.checkpoint().expect("checkpoint");
    }

    let pool = BufferPool::new(smgr, 64);
    // Working set: blocks 0..32 read normally.
    for b in 0..32 {
        drop(pool.read_buffer(rel, ForkNumber::Main, b).expect("read"));
    }
    // Sequential scan of 150 other blocks through an 8-frame ring.
    let mut ring = pool
        .access_strategy(BufferAccessStrategyType::BulkRead)
        .expect("ring");
    assert_eq!(ring.ring_len(), 8);
    for b in 50..200 {
        let buf = pool
            .read_buffer_extended(
                rel,
                ForkNumber::Main,
                b,
                ReadBufferMode::Normal,
                Some(&mut ring),
            )
            .expect("scan");
        assert_eq!(pool.buffer_state(buf.id()).usage_count, 1);
    }
    for b in 0..32 {
        assert!(resident(&pool, rel, b), "block {b} survived the bulk scan");
    }
}

#[test]
fn zero_mode_skips_disk_read() {
    let (_tmp, smgr, rel) = setup("zero");
    let pool = BufferPool::new(smgr, 8);
    populate(&pool, rel, 1);
    pool.checkpoint().expect("checkpoint");
    pool.drop_relation_buffers(rel, ForkNumber::Main, 0)
        .expect("drop");

    let before = pool.stats().reads;
    let buf = pool
        .read_buffer_extended(rel, ForkNumber::Main, 0, ReadBufferMode::Zero, None)
        .expect("zero read");
    assert!(buf.read().bytes.iter().all(|&b| b == 0));
    assert_eq!(pool.stats().reads, before);
}

#[test]
fn truncate_discards_buffers_and_file_blocks() {
    let (_tmp, smgr, rel) = setup("truncate");
    let pool = BufferPool::new(Arc::clone(&smgr), 16);
    populate(&pool, rel, 10);

    let pinned = pool.read_buffer(rel, ForkNumber::Main, 7).expect("read");
    assert!(matches!(
        pool.truncate_relation(rel, ForkNumber::Main, 5),
        Err(BufferError::BufferPinned(_))
    ));
    drop(pinned);

    pool.truncate_relation(rel, ForkNumber::Main, 5)
        .expect("truncate");
    assert_eq!(smgr.nblocks(rel, ForkNumber::Main).expect("nblocks"), 5);
    for b in 5..10 {
        assert!(!resident(&pool, rel, b));
    }
    assert!(pool.read_buffer(rel, ForkNumber::Main, 7).is_err());
    assert_eq!(first_item(&pool, rel, 4), "block-4");
    // Extension continues after the new end.
    let buf = pool
        .extend_buffer(rel, ForkNumber::Main, None)
        .expect("extend");
    assert_eq!(buf.block_number(), 5);
}

#[derive(Debug, Default)]
struct RecordingWal {
    flushed: Mutex<Vec<Lsn>>,
}

impl WalFlusher for RecordingWal {
    fn flush(&self, upto: Lsn) -> io::Result<()> {
        self.flushed.lock().expect("lock").push(upto);
        Ok(())
    }

    fn needs_flush(&self, lsn: Lsn) -> bool {
        self.flushed.lock().expect("lock").iter().all(|&f| f < lsn)
    }
}

#[test]
fn wal_is_flushed_up_to_page_lsn_before_write() {
    let (_tmp, smgr, rel) = setup("wal");
    let wal = Arc::new(RecordingWal::default());
    let pool = BufferPool::with_wal(smgr, 8, Arc::clone(&wal) as Arc<dyn WalFlusher>);

    let buf = pool
        .extend_buffer(rel, ForkNumber::Main, None)
        .expect("extend");
    {
        let mut page = buf.write();
        *page = Page::new_heap();
        page.header_mut().pd_lsn = 0xABCD;
        page.mark_dirty();
    }
    assert!(pool.flush_buffer(&buf).expect("flush"));
    assert!(!pool.flush_buffer(&buf).expect("flush"), "already clean");
    assert_eq!(*wal.flushed.lock().expect("lock"), vec![0xABCD]);
    assert!(!pool.buffer_state(buf.id()).dirty);
}

#[test]
fn bgwriter_cleans_only_reclaimable_dirty_buffers() {
    let (_tmp, smgr, rel) = setup("bgwriter");
    let pool = Arc::new(BufferPool::new(smgr, 8));
    // Pages 0..8 fill the free list. Page 8 triggers a sweep that ages every frame to
    // usage 0 and evicts frame 0; pages 9..11 then take frames 1..3. Frames 4..7
    // (pages 4..7) are dirty with usage 0, right in front of the clock hand.
    populate(&pool, rel, 12);
    let dirty = |b: u32| {
        let id = pool
            .lookup(&BufferTag::new(rel, ForkNumber::Main, b))
            .expect("resident");
        pool.buffer_state(id)
    };
    for b in 4..8 {
        assert_eq!(dirty(b).usage_count, 0);
        assert!(dirty(b).dirty);
    }

    assert_eq!(
        pool.bgwriter_lru_scan(2).expect("scan"),
        2,
        "lru_maxpages cap"
    );
    assert_eq!(pool.bgwriter_lru_scan(100).expect("scan"), 2);
    assert_eq!(pool.bgwriter_lru_scan(100).expect("scan"), 0);
    for b in 4..8 {
        assert!(
            !dirty(b).dirty,
            "page {b} pre-cleaned for the next victim search"
        );
    }
    for b in 8..12 {
        assert!(dirty(b).dirty, "recently used page {b} left alone");
    }

    let bg = lokey_buffer::BackgroundWriter::spawn(
        Arc::clone(&pool),
        std::time::Duration::from_millis(1),
        10,
    );
    bg.shutdown();
    assert_eq!(pool.checkpoint().expect("checkpoint"), 4);
    assert_eq!(
        pool.checkpoint().expect("checkpoint"),
        0,
        "nothing left dirty"
    );
}

#[test]
fn concurrent_increments_through_tiny_pool() {
    const THREADS: u32 = 8;
    const PAGES: u32 = 24;
    const ITERS: u32 = 400;

    let (_tmp, smgr, rel) = setup("concurrent");
    // Each worker holds at most one pin at a time (its page or an eviction victim),
    // so 10 frames for 8 workers can never run out of unpinned buffers.
    let pool = Arc::new(BufferPool::new(Arc::clone(&smgr), 10));
    for _ in 0..PAGES {
        let buf = pool
            .extend_buffer(rel, ForkNumber::Main, None)
            .expect("extend");
        let mut page = buf.write();
        *page = Page::new_heap();
        page.add_item(&0u64.to_le_bytes()).expect("add");
        page.mark_dirty();
    }

    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let pool = Arc::clone(&pool);
            thread::spawn(move || {
                for i in 0..ITERS {
                    let blk = (t * 7 + i * 5) % PAGES;
                    let buf = pool.read_buffer(rel, ForkNumber::Main, blk).expect("read");
                    let mut page = buf.write();
                    let item = page.get_item_mut(1).expect("item").expect("present");
                    let v = u64::from_le_bytes(item[..8].try_into().expect("8 bytes"));
                    item[..8].copy_from_slice(&(v + 1).to_le_bytes());
                    page.mark_dirty();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker");
    }

    pool.checkpoint().expect("checkpoint");
    let fresh = BufferPool::new(smgr, 4);
    let mut total = 0u64;
    for blk in 0..PAGES {
        let buf = fresh.read_buffer(rel, ForkNumber::Main, blk).expect("read");
        let page = buf.read();
        let item = page.get_item(1).expect("item").expect("present");
        total += u64::from_le_bytes(item[..8].try_into().expect("8 bytes"));
    }
    assert_eq!(total, u64::from(THREADS * ITERS));
    assert!(
        pool.stats().evictions > 0,
        "pool was under eviction pressure"
    );
}
