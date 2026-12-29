//! The file system as the kernel sees it.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, SystemTime};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags,
    IoctlFlags, KernelConfig, LockOwner, Mode, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyIoctl, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, SecurityContext, SetAttr, TimeOrNow, WriteFlags,
};
use parking_lot::RwLock;

use crate::file::{File, Usage};
use crate::housekeeper::{Housekeeper, Policy};
use crate::stats::{self, Stats};
use crate::store::Store;
use crate::tree::{Body, Directory, Node, Tree};
use crate::ttl::{self, Ttl};

/// Names change only through the kernel, which can thus keep them. So do most attributes, but
/// not how much memory a file takes
const ENTRY_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const ATTR_TTL: Duration = Duration::from_secs(1);

/// What a file or directory counts as taking on top of its contents, about right for one with
/// a name of ordinary length
const NODE_SIZE: usize = 512;

pub struct ZstdMemFs(Arc<Shared>);

struct Shared {
    tree: Arc<RwLock<Tree>>,
    store: Arc<Store>,
    housekeeper: Arc<Housekeeper>,
    level: i32,
}

impl ZstdMemFs {
    /// `root` has the attributes that the root directory is to start with.
    pub fn new(
        store: Arc<Store>,
        level: i32,
        policy: Policy,
        root: &std::fs::Metadata,
    ) -> ZstdMemFs {
        use std::os::unix::fs::MetadataExt;
        let root = Node::new(
            Body::Directory(Directory::default()),
            (root.mode() & 0o7777) as u16,
            root.uid(),
            root.gid(),
            store.charge(NODE_SIZE),
        );
        let tree = Arc::new(RwLock::new(Tree::new(root)));
        ZstdMemFs(Arc::new(Shared {
            housekeeper: Arc::new(Housekeeper::new(tree.clone(), store.clone(), policy)),
            tree,
            store,
            level,
        }))
    }

    /// Someone has to have it run.
    pub fn housekeeper(&self) -> Arc<Housekeeper> {
        self.0.housekeeper.clone()
    }
}

impl Shared {
    fn file(&self, ino: INodeNo) -> Result<Arc<File>, Errno> {
        match &self.tree.read().get(ino.0)?.body {
            Body::File(file) => Ok(file.clone()),
            Body::Directory(_) => Err(Errno::EISDIR),
            _ => Err(Errno::EINVAL),
        }
    }

    fn make(
        &self,
        parent: INodeNo,
        name: &OsStr,
        body: Body,
        perm: u16,
        owner: Owner,
        open: bool,
    ) -> Result<FileAttr, Errno> {
        if !self.housekeeper.make_room(NODE_SIZE) {
            return Err(Errno::ENOSPC);
        }
        let charge = self.store.charge(NODE_SIZE);
        let node = Node::new(body, perm, owner.uid, owner.gid, charge);
        let node = if open { node.opened() } else { node };
        self.tree.write().add(parent.0, name, node)
    }

    fn new_file(&self) -> Body {
        Body::File(Arc::new(File::new(self.store.clone())))
    }

    fn write(&self, ino: INodeNo, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        self.file(ino)?.write(offset, data)?;
        self.tree.write().changed(ino.0)?;
        self.housekeeper.check();
        Ok(data.len() as u32)
    }

    /// Reply to a write, once the pool has caught up enough.
    fn reply_written(&self, reply: ReplyWrite, result: Result<u32, Errno>) {
        match result {
            Ok(len) => {
                let compressors = &self.store.compressors;
                compressors.when_down_to(self.store.backlog(), move || reply.written(len));
            }
            Err(err) => reply.error(err),
        }
    }

    fn setattr(&self, ino: INodeNo, changes: &SetAttr) -> Result<FileAttr, Errno> {
        if let Some(size) = changes.size {
            self.file(ino)?.truncate(size)?;
            self.housekeeper.check();
        }
        let mut tree = self.tree.write();
        tree.used(ino.0)?;
        let node = tree.get_mut(ino.0)?;
        let now = SystemTime::now();
        let time = |time| match time {
            TimeOrNow::SpecificTime(time) => time,
            TimeOrNow::Now => now,
        };
        if let Some(mode) = changes.mode {
            node.perm = mode.bits();
        }
        node.uid = changes.uid.unwrap_or(node.uid);
        node.gid = changes.gid.unwrap_or(node.gid);
        if changes.size.is_some() {
            node.mtime = now;
        }
        node.atime = changes.atime.map_or(node.atime, time);
        node.mtime = changes.mtime.map_or(node.mtime, time);
        node.ctime = now;
        Ok(node.attr(ino.0))
    }

    fn ttl(&self, argument: &[u8]) -> Result<Vec<u8>, Errno> {
        let request = ttl::Request::from_bytes(argument).ok_or(Errno::EINVAL)?;
        let ttl = self.tree.read().ttl(request.ino)?;
        Ok(ttl::Request::answer(ttl, self.housekeeper.policy.ttl).to_vec())
    }

    /// The owner of a file can have it removed this way, which others are not to.
    fn set_ttl(&self, argument: &[u8], uid: Option<u32>) -> Result<(), Errno> {
        let request = ttl::Request::from_bytes(argument).ok_or(Errno::EINVAL)?;
        let mut tree = self.tree.write();
        let owner = tree.get(request.ino)?.uid;
        if ![Some(0), Some(owner)].contains(&uid) {
            return Err(Errno::EPERM);
        }
        tree.set_ttl(request.ino, request.ttl())?;
        self.housekeeper.look();
        Ok(())
    }

    fn stats(&self) -> io::Result<Stats> {
        let mut files = Vec::new();
        let (mut directories, mut own_ttl_files) = (0, 0);
        for node in self.tree.read().nodes() {
            own_ttl_files += i64::from(node.ttl != Ttl::Default);
            match &node.body {
                Body::File(file) => files.push(file.clone()),
                Body::Directory(_) => directories += 1,
                _ => {}
            }
        }
        let mut total = Usage::default();
        for file in &files {
            let usage = file.usage();
            total.raw_bytes += usage.raw_bytes;
            total.compressed_blocks += usage.compressed_blocks;
            total.incompressible_blocks += usage.incompressible_blocks;
            total.uncompressed_blocks += usage.uncompressed_blocks;
        }
        let (pool, totals) = (&self.store.compressors, &self.store.totals);
        let (priority, policy) = (pool.priority(), self.housekeeper.policy);
        let load = |total: &AtomicU64| total.load(Relaxed) as i64;
        Ok(Stats {
            raw_bytes: total.raw_bytes as i64,
            allocated_bytes: self.store.used() as i64,
            limit_bytes: self.store.limit() as i64,
            retention_bytes: policy.retention.unwrap_or(0) as i64,
            ttl_seconds: policy.ttl.map_or(0, |ttl| ttl.as_secs() as i64),
            own_ttl_files,
            removed_files: load(&self.housekeeper.removed_files),
            removed_bytes: load(&self.housekeeper.removed_bytes),
            resident_bytes: stats::resident_bytes()?,
            files: files.len() as i64,
            directories,
            block_size: self.store.block_size() as i64,
            compressed_blocks: total.compressed_blocks as i64,
            incompressible_blocks: total.incompressible_blocks as i64,
            uncompressed_blocks: total.uncompressed_blocks as i64,
            level: self.level.into(),
            threads: pool.threads() as i64,
            nice: priority.nice.unwrap_or_default().into(),
            ionice: priority.io.map_or(0, |io| io.to_raw().into()),
            compress_bytes_in: load(&totals.compress_bytes_in),
            compress_bytes_out: load(&totals.compress_bytes_out),
            compress_cpu_ns: load(&totals.compress_cpu_ns),
            decompressed_blocks: load(&totals.decompressed),
            decompress_ns: load(&totals.decompress_ns),
            cached_blocks: load(&totals.cached),
        })
    }
}

fn reply_entry(reply: ReplyEntry, result: Result<FileAttr, Errno>) {
    match result {
        Ok(attr) => reply.entry_with_ttls(&ATTR_TTL, &ENTRY_TTL, &attr, Generation(0)),
        Err(err) => reply.error(err),
    }
}

fn reply_attr(reply: ReplyAttr, result: Result<FileAttr, Errno>) {
    match result {
        Ok(attr) => reply.attr(&ATTR_TTL, &attr),
        Err(err) => reply.error(err),
    }
}

/// Reply to what removes a name. If that was the last of a node, it is freed only now, with
/// neither the tree locked nor the caller waiting.
fn reply_removed(reply: ReplyEmpty, result: Result<Option<Node>, Errno>) {
    match result {
        Ok(removed) => {
            reply.ok();
            drop(removed);
        }
        Err(err) => reply.error(err),
    }
}

// What is not here is answered as not implemented, which the kernel remembers. For flush() and
// fsync() it takes that as success, and there is nowhere to write to
impl Filesystem for ZstdMemFs {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Not having it is no error, just slower
        let _ = config.add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS);
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        reply_entry(reply, self.0.tree.read().lookup(parent.0, name));
    }

    fn forget(&self, _: &Request, ino: INodeNo, nlookup: u64) {
        let gone = self.0.tree.write().forget(ino.0, nlookup);
        if gone.is_some() {
            drop(gone);
            self.0.housekeeper.check();
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let attr = self.0.tree.read().get(ino.0).map(|node| node.attr(ino.0));
        reply_attr(reply, attr);
    }

    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        changes: SetAttr,
        _: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        reply_attr(reply, self.0.setattr(ino, &changes));
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.0.tree.read().get(ino.0).map(|node| &node.body) {
            Ok(Body::Symlink(target)) => reply.data(target.as_encoded_bytes()),
            Ok(_) => reply.error(Errno::EINVAL),
            Err(err) => reply.error(err),
        }
    }

    fn mknod(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        kind: FileType,
        mode: Mode,
        _: Mode,
        rdev: u32,
        owner: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let body = match kind {
            FileType::RegularFile => self.0.new_file(),
            FileType::Directory | FileType::Symlink => return reply.error(Errno::EINVAL),
            _ => Body::Special(kind, rdev),
        };
        let made = self.0.make(parent, name, body, mode.bits(), owner, false);
        reply_entry(reply, made);
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        owner: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let body = Body::Directory(Directory::default());
        reply_entry(
            reply,
            self.0.make(parent, name, body, mode.bits(), owner, false),
        );
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let removed = self.0.tree.write().unlink(parent.0, name);
        reply_removed(reply, removed);
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let removed = self.0.tree.write().rmdir(parent.0, name);
        reply_removed(reply, removed);
    }

    fn symlink(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        owner: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let body = Body::Symlink(OsString::from(target));
        reply_entry(reply, self.0.make(parent, name, body, 0o777, owner, false));
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let mut tree = self.0.tree.write();
        let replaced = tree.rename(parent.0, name, new_parent.0, new_name, flags);
        drop(tree);
        reply_removed(reply, replaced);
    }

    fn link(&self, _: &Request, ino: INodeNo, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        reply_entry(reply, self.0.tree.write().link(ino.0, parent.0, name));
    }

    fn open(&self, _: &Request, ino: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        match self.0.tree.read().open(ino.0) {
            // Contents change only through the kernel, which can thus keep what it has cached
            Ok(()) => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
            Err(err) => reply.error(err),
        }
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        _: OpenFlags,
        _: bool,
        owner: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let body = self.0.new_file();
        match self.0.make(parent, name, body, mode.bits(), owner, true) {
            Ok(attr) => reply.created_with_ttls(
                &ATTR_TTL,
                &ENTRY_TTL,
                &attr,
                Generation(0),
                FileHandle(0),
                FopenFlags::FOPEN_KEEP_CACHE,
            ),
            Err(err) => reply.error(err),
        }
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let read = |file: Arc<File>| Ok(file.read(offset, size as usize)?);
        match self.0.file(ino).and_then(read) {
            Ok(pieces) => reply.data_vectored(&pieces.as_io_slices()),
            Err(err) => reply.error(err),
        }
    }

    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if self.0.store.has_room(data.len()) {
            return self.0.reply_written(reply, self.0.write(ino, offset, data));
        }
        // Blocks that wait to be compressed count at their full size. There may be room once
        // they no longer do
        let (shared, data) = (self.0.clone(), data.to_vec());
        self.0.store.compressors.when_down_to(0, move || {
            let written = if shared.housekeeper.make_room(data.len()) {
                shared.write(ino, offset, &data)
            } else {
                Err(Errno::ENOSPC)
            };
            shared.reply_written(reply, written);
        });
    }

    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        if let Ok(node) = self.0.tree.read().close(ino.0)
            && let Body::File(file) = &node.body
        {
            file.close();
            if node.ttl != Ttl::Default {
                self.0.housekeeper.look();
            }
        }
        self.0.housekeeper.check();
        reply.ok();
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let add = |ino, cookie, kind, name: &OsStr| reply.add(INodeNo(ino), cookie, kind, name);
        match self.0.tree.read().list(ino.0, offset, add) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        const UNIT: u64 = 4096;
        let store = &self.0.store;
        let files = self.0.tree.read().nodes().count() as u64;
        let free = store.limit().saturating_sub(store.used());
        let more_files = free / NODE_SIZE as u64;
        reply.statfs(
            store.limit() / UNIT,
            free / UNIT,
            free / UNIT,
            files + more_files,
            more_files,
            UNIT as u32,
            255,
            UNIT as u32,
        );
    }

    fn ioctl(
        &self,
        request: &Request,
        _: INodeNo,
        _: FileHandle,
        _: IoctlFlags,
        cmd: u32,
        argument: &[u8],
        _: u32,
        reply: ReplyIoctl,
    ) {
        const STATS: u32 = stats::IOCTL as u32;
        const GET_TTL: u32 = ttl::GET as u32;
        const SET_TTL: u32 = ttl::SET as u32;
        let result = match cmd {
            STATS => match self.0.stats() {
                Ok(stats) => Ok(stats.as_bytes().to_vec()),
                Err(err) => Err(err.into()),
            },
            GET_TTL => self.0.ttl(argument),
            SET_TTL => self.0.set_ttl(argument, request.uid()).map(|()| vec![]),
            _ => Err(Errno::ENOTTY),
        };
        match result {
            Ok(answer) => reply.ioctl(0, &answer),
            Err(err) => reply.error(err),
        }
    }
}
