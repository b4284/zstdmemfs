//! The contents of a file: blocks that are compressed one by one, so that a read anywhere
//! costs decompressing the blocks it touches and no others.
//!
//! A block that is being written is kept as it is. Once it is full, or the writer has moved on
//! or closed the file, it is handed to the compression pool, which swaps it for its compressed
//! form unless it has been written to again by then.

use std::collections::BTreeMap;
use std::io::{self, IoSlice};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};

use parking_lot::{Mutex, RwLock};

use crate::codec::Compressor;
use crate::daemon::log;
use crate::store::{Frame, MAX_BLOCK_SIZE, Raw, Store};

/// How many bytes to decompress ahead of a reader that goes through a file in order
const READ_AHEAD: usize = 1 << 20;

pub struct File {
    store: Arc<Store>,
    /// Changed only with `blocks` locked, but read without
    size: AtomicU64,
    allocated: AtomicU64,
    /// How many blocks the pool has yet to be done with
    sealed: AtomicU64,
    blocks: RwLock<Blocks>,
    reader: Mutex<Reader>,
}

#[derive(Default)]
struct Blocks {
    /// By index. Where there is none, or where it ends early, the file reads as zeros
    blocks: BTreeMap<u64, Block>,
    /// The block last written to, if it has yet to be handed to the pool
    open: Option<u64>,
}

#[derive(Clone)]
enum Block {
    Raw(Arc<Raw>),
    Frame(Arc<Frame>),
}

impl Block {
    fn raw_len(&self) -> usize {
        match self {
            Block::Raw(raw) => raw.as_slice().len(),
            Block::Frame(frame) => frame.raw_len(),
        }
    }

    fn size(&self) -> u64 {
        match self {
            Block::Raw(raw) => raw.size() as u64,
            Block::Frame(frame) => frame.size() as u64,
        }
    }
}

/// How the blocks of a file are kept.
#[derive(Default)]
pub struct Usage {
    /// Bytes in blocks, as opposed to in holes
    pub raw_bytes: u64,
    pub compressed_blocks: u64,
    pub incompressible_blocks: u64,
    pub uncompressed_blocks: u64,
}

impl File {
    pub fn new(store: Arc<Store>) -> File {
        File {
            store,
            size: AtomicU64::new(0),
            allocated: AtomicU64::new(0),
            sealed: AtomicU64::new(0),
            blocks: RwLock::default(),
            reader: Mutex::default(),
        }
    }

    pub fn size(&self) -> u64 {
        self.size.load(Relaxed)
    }

    /// The memory that the contents take.
    pub fn allocated(&self) -> u64 {
        self.allocated.load(Relaxed)
    }

    /// Whether `allocated` stays as it is until something is written.
    pub fn is_settled(&self) -> bool {
        self.sealed.load(Acquire) == 0 && self.blocks.read().open.is_none()
    }

    /// How much there is to decompress for `len` bytes to be read, unless it is at hand.
    pub fn to_decompress(&self, offset: u64, len: usize) -> usize {
        let block_size = self.store.block_size() as u64;
        let end = offset.saturating_add(len as u64);
        let blocks = self.blocks.read();
        let found = blocks
            .blocks
            .range(offset / block_size..end.div_ceil(block_size));
        found
            .filter(|(_, block)| matches!(block, Block::Frame(frame) if frame.stored().is_none()))
            .map(|(_, block)| block.raw_len())
            .sum()
    }

    /// Read up to `len` bytes, fewer only at the end of the file.
    pub fn read(&self, offset: u64, len: usize) -> io::Result<Pieces> {
        let block_size = self.store.block_size() as u64;
        // Take the blocks and let go of the lock: decompressing them needs none
        let found: Vec<(Option<Block>, Range<usize>)> = {
            let blocks = self.blocks.read();
            let end = offset.saturating_add(len as u64).min(self.size());
            if offset < end {
                self.read_ahead(&blocks, offset / block_size..end.div_ceil(block_size));
            }
            let mut found = Vec::new();
            let mut at = offset;
            while at < end {
                let index = at / block_size;
                let start = (at % block_size) as usize;
                let until = (end - index * block_size).min(block_size) as usize;
                found.push((blocks.blocks.get(&index).cloned(), start..until));
                at = index * block_size + until as u64;
            }
            found
        };

        let mut pieces = Vec::with_capacity(found.len());
        for (block, range) in found {
            let raw_len = block.as_ref().map_or(0, Block::raw_len);
            let data = range.start.min(raw_len)..range.end.min(raw_len);
            let zeros = range.len() - data.len();
            if let Some(block) = block
                && !data.is_empty()
            {
                pieces.push(match block {
                    Block::Raw(raw) => Piece::Raw(raw, data),
                    Block::Frame(frame) if frame.stored().is_some() => Piece::Stored(frame, data),
                    Block::Frame(frame) => Piece::Cached(self.store.decompress(&frame)?, data),
                });
            }
            if zeros > 0 {
                pieces.push(Piece::Zeros(zeros));
            }
        }
        Ok(Pieces(pieces))
    }

    /// Have the blocks decompressed that are likely to be read next, if `range` is being read
    /// after those before or behind it.
    fn read_ahead(&self, blocks: &Blocks, range: Range<u64>) {
        let count = (READ_AHEAD / self.store.block_size()).clamp(1, 32);
        let ahead = |frame: &Block| {
            if let Block::Frame(frame) = frame
                && frame.stored().is_none()
            {
                self.store.decompress_ahead(frame.clone());
            }
        };
        match self.reader.lock().next(&range) {
            1.. => {
                let next = blocks.blocks.range(range.end..range.end + count as u64);
                next.for_each(|(_, block)| ahead(block));
            }
            // Requests can come out of order. Once is no reason to turn around
            ..-1 => {
                let next = range.start.saturating_sub(count as u64)..range.start;
                blocks
                    .blocks
                    .range(next)
                    .rev()
                    .for_each(|(_, block)| ahead(block));
            }
            _ => {}
        }
    }

    pub fn write(self: &Arc<Self>, offset: u64, data: &[u8]) -> io::Result<()> {
        let block_size = self.store.block_size();
        let mut guard = self.blocks.write();
        let blocks = &mut *guard;
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let index = at / block_size as u64;
            let start = (at % block_size as u64) as usize;
            let chunk = &data[done..data.len().min(done + block_size - start)];
            let end = start + chunk.len();

            let before = blocks.blocks.get(&index).map_or(0, Block::size);
            let raw = self.writable(blocks, index, start..end)?;
            raw.write_at(start, chunk, block_size);
            self.reallocated(before, raw.size() as u64);

            let previous = if end == block_size {
                self.seal(blocks, index);
                blocks.open.take()
            } else {
                blocks.open.replace(index)
            };
            if let Some(previous) = previous
                && previous != index
            {
                self.seal(blocks, previous);
            }
            done += chunk.len();
        }
        self.size.fetch_max(offset + data.len() as u64, Relaxed);
        Ok(())
    }

    pub fn truncate(self: &Arc<Self>, size: u64) -> io::Result<()> {
        let block_size = self.store.block_size() as u64;
        let mut blocks = self.blocks.write();
        if size < self.size() {
            let index = size / block_size;
            let keep = (size % block_size) as usize;
            // Cut the block that the end is in, so that it reads as zeros should the file grow
            if keep > 0
                && let Some(block) = blocks.blocks.get(&index)
                && block.raw_len() > keep
            {
                let before = block.size();
                let raw = match block {
                    Block::Raw(raw) => raw.as_slice()[..keep].to_vec(),
                    Block::Frame(frame) => {
                        let mut raw = frame.to_vec(0)?;
                        raw.truncate(keep);
                        raw.shrink_to_fit();
                        raw
                    }
                };
                let raw = Raw::new(&self.store, raw);
                self.reallocated(before, raw.size() as u64);
                blocks.blocks.insert(index, Block::Raw(Arc::new(raw)));
                self.seal(&blocks, index);
                blocks.open.take_if(|open| *open == index);
            }
            let first_gone = size.div_ceil(block_size);
            blocks.open.take_if(|open| *open >= first_gone);
            let gone = blocks.blocks.split_off(&first_gone);
            self.reallocated(gone.values().map(Block::size).sum(), 0);
        }
        self.size.store(size, Relaxed);
        Ok(())
    }

    /// Have the block last written to compressed, for when no more is to be written.
    pub fn close(self: &Arc<Self>) {
        let mut blocks = self.blocks.write();
        if let Some(open) = blocks.open.take() {
            self.seal(&blocks, open);
        }
    }

    pub fn usage(&self) -> Usage {
        let mut usage = Usage::default();
        for block in self.blocks.read().blocks.values() {
            usage.raw_bytes += block.raw_len() as u64;
            match block {
                Block::Raw(_) => usage.uncompressed_blocks += 1,
                Block::Frame(frame) if frame.stored().is_some() => usage.incompressible_blocks += 1,
                Block::Frame(_) => usage.compressed_blocks += 1,
            }
        }
        usage
    }

    /// The block at `index`, ready for `range` of it to be written.
    fn writable<'a>(
        &self,
        blocks: &'a mut Blocks,
        index: u64,
        range: Range<usize>,
    ) -> io::Result<&'a mut Raw> {
        let block = match blocks.blocks.entry(index) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Block::Raw(Arc::new(Raw::new(&self.store, Vec::new()))))
            }
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        };
        let replaces_all = range.start == 0 && range.end >= block.raw_len();
        let in_use = match block {
            // The pool or a reader has it too. Neither may see it change
            Block::Raw(raw) => Arc::get_mut(raw).is_none(),
            Block::Frame(_) => true,
        };
        if in_use {
            let data = match block {
                _ if replaces_all => Vec::new(),
                Block::Raw(raw) => {
                    let mut data = Vec::with_capacity(range.end.max(raw.as_slice().len()));
                    data.extend_from_slice(raw.as_slice());
                    data
                }
                Block::Frame(frame) => frame.to_vec(range.end)?,
            };
            *block = Block::Raw(Arc::new(Raw::new(&self.store, data)));
        }
        match block {
            Block::Raw(raw) => Ok(Arc::get_mut(raw).expect("it was just made, or not in use")),
            Block::Frame(_) => unreachable!("it was just replaced"),
        }
    }

    /// Hand a block to the pool to be compressed.
    fn seal(self: &Arc<Self>, blocks: &Blocks, index: u64) {
        let Some(Block::Raw(raw)) = blocks.blocks.get(&index) else {
            return;
        };
        self.sealed.fetch_add(1, Relaxed);
        let (file, raw) = (Arc::downgrade(self), raw.clone());
        self.store.compressors.submit(move |compressor| {
            if let Some(file) = file.upgrade() {
                file.compress(index, &raw, compressor);
                file.sealed.fetch_sub(1, Release);
            }
        });
    }

    fn compress(&self, index: u64, raw: &Arc<Raw>, compressor: &mut Compressor) {
        let is_current = |blocks: &Blocks| matches!(blocks.blocks.get(&index), Some(Block::Raw(current)) if Arc::ptr_eq(current, raw));
        if !is_current(&self.blocks.read()) {
            return;
        }
        let frame = match self.store.compress(raw.as_slice(), compressor) {
            Ok(frame) => frame,
            Err(err) => return log(format_args!("keeping a block uncompressed: {err}")),
        };
        let mut blocks = self.blocks.write();
        if is_current(&blocks) {
            self.reallocated(raw.size() as u64, frame.size() as u64);
            blocks.blocks.insert(index, Block::Frame(Arc::new(frame)));
        }
    }

    fn reallocated(&self, before: u64, after: u64) {
        self.allocated.fetch_add(after, Relaxed);
        self.allocated.fetch_sub(before, Relaxed);
    }
}

/// Where a file is being read, to tell whether that is in order.
#[derive(Default)]
struct Reader {
    /// The blocks that the last read touched
    last: Option<Range<u64>>,
    /// How many reads in a row went on to blocks further on, or if negative, further back
    streak: i32,
}

impl Reader {
    /// Returns the streak with a read of `range`.
    fn next(&mut self, range: &Range<u64>) -> i32 {
        let Some(last) = self.last.replace(range.clone()) else {
            return 0;
        };
        self.streak = if last.contains(&range.start) && last.contains(&(range.end - 1)) {
            // Another part of the same
            self.streak
        } else if (last.start..=last.end + 1).contains(&range.start) {
            self.streak.max(0) + 1
        } else if (last.start..=last.end).contains(&range.end) {
            self.streak.min(0) - 1
        } else {
            0
        };
        self.streak
    }
}

/// What a read found, piece by piece, without copying it together.
pub struct Pieces(Vec<Piece>);

enum Piece {
    Raw(Arc<Raw>, Range<usize>),
    Stored(Arc<Frame>, Range<usize>),
    Cached(Arc<Vec<u8>>, Range<usize>),
    Zeros(usize),
}

static ZEROS: [u8; MAX_BLOCK_SIZE] = [0; MAX_BLOCK_SIZE];

impl Pieces {
    pub fn as_io_slices(&self) -> Vec<IoSlice<'_>> {
        let slices = self.0.iter().map(Piece::as_slice);
        slices.map(IoSlice::new).collect()
    }
}

impl Piece {
    fn as_slice(&self) -> &[u8] {
        match self {
            Piece::Raw(raw, range) => &raw.as_slice()[range.clone()],
            Piece::Stored(frame, range) => {
                &frame.stored().expect("it is not compressed")[range.clone()]
            }
            Piece::Cached(raw, range) => &raw[range.clone()],
            Piece::Zeros(len) => &ZEROS[..*len],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Pool;
    use crate::priority::Priority;
    use std::sync::mpsc;

    const BLOCK: usize = 4096;

    fn store() -> Arc<Store> {
        let compressors = Pool::new("test", 3, Priority::default(), || Compressor::new(-1));
        Store::new(BLOCK, 1 << 30, compressors.unwrap()).unwrap()
    }

    fn read(file: &File, offset: u64, len: usize) -> Vec<u8> {
        let pieces = file.read(offset, len).unwrap();
        let slices = pieces.as_io_slices();
        slices.iter().flat_map(|slice| slice.to_vec()).collect()
    }

    fn settle(store: &Store) {
        let (send, receive) = mpsc::channel();
        store
            .compressors
            .when_down_to(0, move || send.send(()).unwrap());
        receive.recv().unwrap();
    }

    /// xorshift64*
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, limit: usize) -> usize {
            (self.next() >> 32) as usize % limit
        }

        /// Text, noise or zeros, for blocks that do and do not compress
        fn data(&mut self, len: usize) -> Vec<u8> {
            match self.below(3) {
                0 => (0..len).map(|_| b"abc \n"[self.below(5)]).collect(),
                1 => (0..len).map(|_| self.next() as u8).collect(),
                _ => vec![0; len],
            }
        }
    }

    #[test]
    fn reads_what_a_plain_vector_would() {
        for seed in 1..=30 {
            let mut random = Random(seed);
            let store = store();
            let file = Arc::new(File::new(store.clone()));
            let mut model: Vec<u8> = Vec::new();
            for step in 0..400 {
                let offset = random.below(12 * BLOCK);
                let longest = [10, BLOCK, 4 * BLOCK][random.below(3)];
                let len = 1 + random.below(longest);
                match random.below(10) {
                    0..=3 => {
                        // Half of the writes start on a block, as large ones do
                        let offset = offset & [!0, !(BLOCK - 1)][random.below(2)];
                        let data = random.data(len);
                        model.resize(model.len().max(offset + len), 0);
                        model[offset..offset + len].copy_from_slice(&data);
                        file.write(offset as u64, &data).unwrap();
                    }
                    4 => {
                        let data = random.data(len);
                        file.write(model.len() as u64, &data).unwrap();
                        model.extend(data);
                    }
                    5 => {
                        model.resize(offset, 0);
                        file.truncate(offset as u64).unwrap();
                    }
                    6 => file.close(),
                    7 => settle(&store),
                    _ => {
                        let start = offset.min(model.len());
                        let end = (offset + len).min(model.len()).max(start);
                        let found = read(&file, offset as u64, len);
                        assert!(found == model[start..end], "seed {seed}, step {step}");
                    }
                }
                assert_eq!(file.size(), model.len() as u64);
            }
            assert!(read(&file, 0, usize::MAX) == model, "seed {seed}");

            // Once all is written, every block is compressed and all memory accounted for
            file.close();
            settle(&store);
            assert!(read(&file, 0, usize::MAX) == model, "seed {seed}");
            assert_eq!(file.usage().uncompressed_blocks, 0);
            assert_eq!(file.allocated(), store.used());
            drop(file);
            assert_eq!(store.used(), 0);
        }
    }

    #[test]
    fn blocks_are_compressed_once_written() {
        let store = store();
        let file = Arc::new(File::new(store.clone()));
        file.write(0, &b"a line of a log\n".repeat(1024)).unwrap();
        file.write(4 * BLOCK as u64, b"the start of a block")
            .unwrap();
        settle(&store);
        let usage = file.usage();
        assert_eq!((usage.compressed_blocks, usage.uncompressed_blocks), (4, 1));
        assert!(file.allocated() < BLOCK as u64);

        // The last block waits for the file to be closed
        file.close();
        settle(&store);
        assert_eq!(file.usage().uncompressed_blocks, 0);
    }

    #[test]
    fn a_seek_decompresses_one_block() {
        let store = store();
        let file = Arc::new(File::new(store.clone()));
        file.write(0, &b"a line of a log\n".repeat(256 * 100))
            .unwrap();
        settle(&store);
        let decompressed = || store.totals.decompressed.load(Relaxed);
        assert_eq!(
            read(&file, 70 * BLOCK as u64 + 16, 16),
            b"a line of a log\n"
        );
        assert_eq!(decompressed(), 1);
        // The rest of the block is at hand
        read(&file, 70 * BLOCK as u64 + 2000, 2000);
        assert_eq!(decompressed(), 1);
    }

    #[test]
    fn reading_in_order_decompresses_ahead() {
        let store = store();
        let file = Arc::new(File::new(store.clone()));
        file.write(0, &b"a line of a log\n".repeat(256 * 400))
            .unwrap();
        settle(&store);
        let (send, receive) = mpsc::channel();
        let decompressed = move || {
            let send = send.clone();
            store
                .decompressors
                .when_down_to(0, move || send.send(()).unwrap());
            receive.recv().unwrap();
            store.totals.decompressed.load(Relaxed)
        };
        let block = |index: u64| file.read(index * BLOCK as u64, BLOCK).map(drop).unwrap();
        block(100);
        assert_eq!(decompressed(), 1);
        block(101);
        assert_eq!(decompressed(), 2 + 32);
        // None of these waits for more than what it reads
        (102..110).for_each(block);
        assert_eq!(decompressed(), 10 + 32);

        // The same backwards, but not for a single step
        block(300);
        block(299);
        assert_eq!(decompressed(), 10 + 32 + 2);
        block(298);
        assert_eq!(decompressed(), 10 + 32 + 3 + 32);
    }

    #[test]
    fn holes_take_no_memory() {
        let store = store();
        let file = Arc::new(File::new(store.clone()));
        file.truncate(1 << 60).unwrap();
        assert_eq!(file.allocated(), 0);
        file.write((1 << 60) - 5, b"tail").unwrap();
        assert_eq!(read(&file, (1 << 60) - 10, 100), b"\0\0\0\0\0tail\0");
        assert!(file.allocated() <= BLOCK as u64);
    }
}
