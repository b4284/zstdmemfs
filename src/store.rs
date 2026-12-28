//! What the files of a mount share: the memory they may use, the compression pool, and the
//! cache of decompressed blocks.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use parking_lot::Mutex;

use crate::pool::Pool;

pub struct Store {
    block_size: usize,
    limit: u64,
    used: Arc<AtomicU64>,
    pub pool: Pool,
    cache: Cache,
    next_frame: AtomicU64,
    pub reads: ReadTotals,
}

/// How reads found the compressed blocks they needed.
#[derive(Default)]
pub struct ReadTotals {
    pub decompressed: AtomicU64,
    pub decompress_ns: AtomicU64,
    pub cached: AtomicU64,
}

impl Store {
    pub fn new(block_size: usize, limit: u64, pool: Pool) -> Arc<Store> {
        assert!(block_size.is_power_of_two());
        Arc::new(Store {
            block_size,
            limit,
            used: Arc::default(),
            pool,
            cache: Cache::new(block_size),
            next_frame: AtomicU64::new(0),
            reads: ReadTotals::default(),
        })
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
        self.used.load(Relaxed)
    }

    pub fn has_room(&self, bytes: usize) -> bool {
        self.used() + bytes as u64 <= self.limit
    }

    /// Count `bytes` as used until the result is dropped.
    pub fn charge(&self, bytes: usize) -> Charge {
        self.used.fetch_add(bytes as u64, Relaxed);
        Charge {
            used: self.used.clone(),
            bytes,
        }
    }

    /// Keep a block for good, as `zstd` has it or, without one, as it is.
    pub fn frame(&self, raw: &[u8], zstd: Option<&[u8]>) -> Frame {
        let data: Box<[u8]> = zstd.unwrap_or(raw).into();
        Frame {
            id: self.next_frame.fetch_add(1, Relaxed),
            raw_len: raw.len(),
            compressed: zstd.is_some(),
            _charge: self.charge(data.len()),
            data,
        }
    }

    /// The contents of a compressed frame.
    pub fn decompress(&self, frame: &Frame) -> io::Result<Arc<Vec<u8>>> {
        debug_assert!(frame.compressed);
        let slot = self.cache.slot(frame.id);
        // Whoever comes second waits here. The kernel often asks for both halves of a block at
        // once, and decompressing it twice would take no less time
        let mut slot = slot.lock();
        if let Some(raw) = &*slot {
            self.reads.cached.fetch_add(1, Relaxed);
            return Ok(raw.clone());
        }
        let start = Instant::now();
        let raw = Arc::new(frame.to_vec(frame.raw_len)?);
        let elapsed = start.elapsed().as_nanos() as u64;
        self.reads.decompressed.fetch_add(1, Relaxed);
        self.reads.decompress_ns.fetch_add(elapsed, Relaxed);
        *slot = Some(raw.clone());
        Ok(raw)
    }
}

/// Memory that counts towards the limit for as long as this lives.
pub struct Charge {
    used: Arc<AtomicU64>,
    bytes: usize,
}

impl Charge {
    fn resize(&mut self, bytes: usize) {
        self.used.fetch_add(bytes as u64, Relaxed);
        self.used.fetch_sub(self.bytes as u64, Relaxed);
        self.bytes = bytes;
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes as u64, Relaxed);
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
        thread_local! {
            static CONTEXT: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
                const { RefCell::new(None) };
        }
        let mut raw = Vec::with_capacity(capacity.max(self.raw_len));
        if let Some(stored) = self.stored() {
            raw.extend_from_slice(stored);
            return Ok(raw);
        }
        CONTEXT.with_borrow_mut(|context| {
            let context = match context {
                Some(context) => context,
                None => context.insert(zstd::bulk::Decompressor::new()?),
            };
            context.decompress_to_buffer(&self.data, &mut raw)
        })?;
        if raw.len() != self.raw_len {
            return Err(io::Error::other("a block decompressed to the wrong size"));
        }
        Ok(raw)
    }
}

/// The blocks last decompressed. The kernel caches what it has read, but it asks for a few
/// pages at a time: this spares decompressing a block again for each part of it.
struct Cache {
    slots: Mutex<VecDeque<(u64, Slot)>>,
    capacity: usize,
}

/// A block, or `None` until it is decompressed, with the slot locked meanwhile.
type Slot = Arc<Mutex<Option<Arc<Vec<u8>>>>>;

const CACHE_BYTES: usize = 8 << 20;

impl Cache {
    fn new(block_size: usize) -> Cache {
        Cache {
            slots: Mutex::default(),
            // Few enough to look through one by one
            capacity: (CACHE_BYTES / block_size).clamp(2, 64),
        }
    }

    /// The slot of the frame `id`, which makes it the last to be replaced.
    fn slot(&self, id: u64) -> Slot {
        let mut slots = self.slots.lock();
        let found = slots.iter().rposition(|(of, _)| *of == id);
        let (_, slot) = found.and_then(|at| slots.remove(at)).unwrap_or_default();
        slots.push_back((id, slot.clone()));
        let replaced = if slots.len() > self.capacity {
            slots.pop_front()
        } else {
            None
        };
        drop(slots);
        drop(replaced);
        slot
    }
}
