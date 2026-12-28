//! What the files of a mount share: the memory they may use, the threads that compress and
//! decompress, and the cache of decompressed blocks.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use parking_lot::Mutex;

use crate::codec::{self, Compressor};
use crate::pool::Pool;
use crate::priority::Priority;

pub const MAX_BLOCK_SIZE: usize = 4 << 20;
const BACKLOG_BYTES: usize = 16 << 20;

pub struct Store {
    block_size: usize,
    limit: u64,
    memory: Arc<Memory>,
    /// Where all compression happens, and nothing else, so that a priority given to these
    /// threads covers all of it and leaves alone those that answer the kernel
    pub compressors: Pool<Compressor>,
    pub decompressors: Pool<()>,
    cache: Cache,
    next_frame: AtomicU64,
    pub totals: Totals,
}

/// What has been done since the start.
#[derive(Default)]
pub struct Totals {
    pub compress_bytes_in: AtomicU64,
    pub compress_bytes_out: AtomicU64,
    pub compress_cpu_ns: AtomicU64,
    pub decompressed: AtomicU64,
    pub decompress_ns: AtomicU64,
    /// Blocks that a read needed and that were decompressed already
    pub cached: AtomicU64,
}

#[derive(Default)]
struct Memory {
    used: AtomicU64,
    /// The most that was used since memory was last given back
    peak: AtomicU64,
}

impl Store {
    pub fn new(
        block_size: usize,
        limit: u64,
        compressors: Pool<Compressor>,
    ) -> io::Result<Arc<Store>> {
        assert!(block_size.is_power_of_two());
        let cpus = std::thread::available_parallelism()?.get();
        Ok(Arc::new(Store {
            block_size,
            limit,
            memory: Arc::default(),
            compressors,
            decompressors: Pool::new("decompress", cpus, Priority::default(), || Ok(()))?,
            cache: Cache::new(block_size),
            next_frame: AtomicU64::new(0),
            totals: Totals::default(),
        }))
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// How much memory the contents may take, compressed or not.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// How much memory they take now.
    pub fn used(&self) -> u64 {
        self.memory.used.load(Relaxed)
    }

    pub fn has_room(&self, bytes: usize) -> bool {
        self.used() + bytes as u64 <= self.limit
    }

    /// Count `bytes` as used until the result is dropped.
    pub fn charge(&self, bytes: usize) -> Charge {
        let mut charge = Charge {
            memory: self.memory.clone(),
            bytes: 0,
        };
        charge.resize(bytes);
        charge
    }

    /// How many blocks may wait to be compressed before those who write more are to wait too:
    /// enough for each thread to find the next one ready, few enough to take little memory.
    pub fn backlog(&self) -> usize {
        let threads = self.compressors.threads();
        (BACKLOG_BYTES / self.block_size).clamp(threads * 2, threads * 8)
    }

    /// Whether enough has been freed that the allocator should be asked to let go of it.
    pub fn has_much_to_give_back(&self) -> bool {
        let used = self.used();
        let freed = self.memory.peak.load(Relaxed).saturating_sub(used);
        freed > (8 << 20) + used / 16
    }

    /// Give memory that was freed back to the system. The allocator keeps what lies between
    /// blocks still in use, which can be most of it, until it is told not to.
    pub fn give_back(&self) {
        self.memory.peak.store(self.used(), Relaxed);
        #[cfg(target_env = "gnu")]
        // SAFETY: always safe to call
        unsafe {
            libc::malloc_trim(0);
        }
    }

    /// Compress a block for good, or keep it as it is where that would save next to nothing.
    pub fn compress(&self, raw: &[u8], compressor: &mut Compressor) -> io::Result<Frame> {
        let start = thread_cpu_ns();
        let zstd = compressor.compress(raw)?;
        let compressed = zstd.len() < raw.len() - raw.len() / 16;
        let data: Box<[u8]> = if compressed { zstd } else { raw }.into();
        let add = |total: &AtomicU64, value| total.fetch_add(value, Relaxed);
        add(&self.totals.compress_cpu_ns, thread_cpu_ns() - start);
        add(&self.totals.compress_bytes_in, raw.len() as u64);
        add(&self.totals.compress_bytes_out, data.len() as u64);
        Ok(Frame {
            id: self.next_frame.fetch_add(1, Relaxed),
            raw_len: raw.len(),
            compressed,
            _charge: self.charge(data.len()),
            data,
        })
    }

    /// The contents of a compressed frame.
    pub fn decompress(&self, frame: &Frame) -> io::Result<Arc<Vec<u8>>> {
        let slot = self.cache.slot(frame.id);
        // Whoever comes second waits here. The kernel often asks for both halves of a block at
        // once, and decompressing it twice would take no less time
        let mut slot = slot.lock();
        if let Some(raw) = &*slot {
            self.totals.cached.fetch_add(1, Relaxed);
            return Ok(raw.clone());
        }
        let raw = Arc::new(self.decompress_uncached(frame)?);
        *slot = Some(raw.clone());
        Ok(raw)
    }

    /// Have a frame that will soon be read decompressed by another thread.
    pub fn decompress_ahead(self: &Arc<Self>, frame: Arc<Frame>) {
        if let Some(slot) = self.cache.new_slot(frame.id) {
            let store = self.clone();
            self.decompressors.submit(move |()| {
                let mut slot = slot.lock();
                if slot.is_none() {
                    // An error shows once the frame is read
                    *slot = store.decompress_uncached(&frame).ok().map(Arc::new);
                }
            });
        }
    }

    fn decompress_uncached(&self, frame: &Frame) -> io::Result<Vec<u8>> {
        let start = Instant::now();
        let raw = frame.to_vec(frame.raw_len)?;
        let elapsed = start.elapsed().as_nanos() as u64;
        self.totals.decompressed.fetch_add(1, Relaxed);
        self.totals.decompress_ns.fetch_add(elapsed, Relaxed);
        Ok(raw)
    }
}

/// Set the allocator up for blocks that are allocated by one thread, freed by another, and not
/// to stay once freed. To be called before there are threads.
pub fn tune_allocator() {
    #[cfg(target_env = "gnu")]
    // SAFETY: always safe to call
    unsafe {
        // It has a heap for each thread by default, and may keep what is free at the end of
        // each. One will do, as there is little to allocate next to what there is to compress
        libc::mallopt(libc::M_ARENA_MAX, 1);
        libc::mallopt(libc::M_TOP_PAD, 4 << 20);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 1 << 30);
        // Blocks are to come from the heap: mapping each would cost more than filling it
        libc::mallopt(libc::M_MMAP_THRESHOLD, 2 * MAX_BLOCK_SIZE as libc::c_int);
    }
}

/// CPU time of this thread. Unlike the time that passes, it says how fast compression is even
/// where a low priority leaves the thread waiting.
fn thread_cpu_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for the call to write to
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// Memory that counts towards the limit for as long as this lives.
pub struct Charge {
    memory: Arc<Memory>,
    bytes: usize,
}

impl Charge {
    fn resize(&mut self, bytes: usize) {
        let before = self.memory.used.fetch_add(bytes as u64, Relaxed);
        self.memory.used.fetch_sub(self.bytes as u64, Relaxed);
        let now = before + bytes as u64 - self.bytes as u64;
        self.memory.peak.fetch_max(now, Relaxed);
        self.bytes = bytes;
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.memory.used.fetch_sub(self.bytes as u64, Relaxed);
    }
}

/// A block that is being written, or that waits to be compressed.
pub struct Raw {
    data: Vec<u8>,
    charge: Charge,
}

impl Raw {
    pub fn new(store: &Store, data: Vec<u8>) -> Raw {
        Raw {
            charge: store.charge(data.capacity()),
            data,
        }
    }

    /// Write `data` at `offset` into the block, of which there can be up to `block_size` bytes.
    pub fn write_at(&mut self, offset: usize, data: &[u8], block_size: usize) {
        let end = offset + data.len();
        debug_assert!(end <= block_size);
        if end > self.data.capacity() {
            // Twice the size each time, but never more than a block
            let capacity = end.max(self.data.capacity() * 2).min(block_size);
            self.data.reserve_exact(capacity - self.data.len());
            self.charge.resize(self.data.capacity());
        }
        if self.data.len() < offset {
            self.data.resize(offset, 0);
        }
        let (over, beyond) = data.split_at(data.len().min(self.data.len() - offset));
        self.data[offset..offset + over.len()].copy_from_slice(over);
        self.data.extend_from_slice(beyond);
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    /// The memory that it takes.
    pub fn size(&self) -> usize {
        self.data.capacity()
    }
}

/// A block that is not being written. It never changes: a write replaces it.
pub struct Frame {
    id: u64,
    raw_len: usize,
    compressed: bool,
    data: Box<[u8]>,
    _charge: Charge,
}

impl Frame {
    pub fn raw_len(&self) -> usize {
        self.raw_len
    }

    /// The memory that it takes.
    pub fn size(&self) -> usize {
        self.data.len()
    }

    /// The contents, if they are not compressed.
    pub fn stored(&self) -> Option<&[u8]> {
        (!self.compressed).then_some(&self.data)
    }

    /// The contents, in a vector that has room for `capacity` bytes.
    pub fn to_vec(&self, capacity: usize) -> io::Result<Vec<u8>> {
        let capacity = capacity.max(self.raw_len);
        if let Some(stored) = self.stored() {
            let mut raw = Vec::with_capacity(capacity);
            raw.extend_from_slice(stored);
            return Ok(raw);
        }
        let raw = codec::decompress(&self.data, capacity)?;
        if raw.len() != self.raw_len {
            return Err(io::Error::other("a block decompressed to the wrong size"));
        }
        Ok(raw)
    }
}

/// The blocks last decompressed, or about to be. The kernel caches what it has read, but it
/// asks for a few pages at a time: this spares decompressing a block again for each part of it.
struct Cache {
    slots: Mutex<VecDeque<(u64, Slot)>>,
    capacity: usize,
}

/// A block, or `None` until it is decompressed. The slot is locked meanwhile.
type Slot = Arc<Mutex<Option<Arc<Vec<u8>>>>>;

const CACHE_BYTES: usize = 16 << 20;

impl Cache {
    fn new(block_size: usize) -> Cache {
        Cache {
            slots: Mutex::default(),
            // Few enough to look through one by one
            capacity: (CACHE_BYTES / block_size).clamp(4, 256),
        }
    }

    /// The slot of the frame `id`, which becomes the last to be replaced.
    fn slot(&self, id: u64) -> Slot {
        let mut slots = self.slots.lock();
        let found = slots.iter().rposition(|(of, _)| *of == id);
        let (_, slot) = found.and_then(|at| slots.remove(at)).unwrap_or_default();
        slots.push_back((id, slot.clone()));
        let replaced = (slots.len() > self.capacity).then(|| slots.pop_front());
        drop(slots);
        drop(replaced);
        slot
    }

    /// The same, but only if the frame has none yet.
    fn new_slot(&self, id: u64) -> Option<Slot> {
        let has_one = self.slots.lock().iter().rev().any(|(of, _)| *of == id);
        (!has_one).then(|| self.slot(id))
    }
}
