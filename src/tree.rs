//! The names and attributes of files.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime};

use fuser::{Errno, FileAttr, FileType, INodeNo, RenameFlags};

use crate::file::File;
use crate::store::Charge;
use crate::ttl::Ttl;

pub const ROOT: u64 = 1;
const NAME_MAX: usize = 255;
const S_ISGID: u16 = 0o2000;

pub struct Tree {
    nodes: HashMap<u64, Node>,
    last: u64,
    epoch: Instant,
    has_ttls: bool,
}

pub struct Node {
    pub body: Body,
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
    nlink: u32,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    crtime: SystemTime,
    /// How many times the kernel has been told of the node and has not yet forgotten it. Until
    /// it has, the node stays, with or without a name: it may be open
    lookups: AtomicU64,
    opens: AtomicU64,
    /// When it was last opened, closed or had its attributes set, in nanoseconds since the
    /// epoch of the tree. What is open is in use
    used_at: AtomicU64,
    pub ttl: Ttl,
    _charge: Charge,
}

pub enum Body {
    File(Arc<File>),
    Directory(Directory),
    Symlink(OsString),
    /// A pipe, socket or device with its number, which the kernel handles itself
    Special(FileType, u32),
    /// A file that was removed for not being used, which the kernel does not know yet
    Gone,
}

/// A file that nobody has open.
pub struct Idle {
    pub ino: u64,
    pub used_at: Duration,
    pub ttl: Ttl,
    pub allocated: u64,
}

/// A name of a file that was removed for not being used.
pub struct Removed {
    pub parent: u64,
    pub ino: u64,
    pub name: Arc<OsStr>,
    pub path: PathBuf,
}

#[derive(Default)]
pub struct Directory {
    parent: u64,
    names: HashMap<Arc<OsStr>, Entry>,
    /// By cookie, which is what `readdir()` goes on from. An entry keeps its own for good, so
    /// that a listing misses none while others come and go
    order: BTreeMap<u64, Arc<OsStr>>,
    last_cookie: u64,
}

#[derive(Clone, Copy)]
struct Entry {
    ino: u64,
    cookie: u64,
}

/// For how long the kernel may keep names and attributes that change only through it
pub const VALID: Duration = Duration::from_secs(24 * 60 * 60);
/// For how long it may keep the attributes of a file that is still being compressed
const UNSETTLED_VALID: Duration = Duration::from_secs(1);

/// The cookies of "." and "..", which come before all others
const DOT: u64 = 1;
const DOT_DOT: u64 = 2;

impl Directory {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    fn insert(&mut self, name: &OsStr, ino: u64) {
        self.last_cookie = self.last_cookie.max(DOT_DOT) + 1;
        let (name, cookie) = (Arc::<OsStr>::from(name), self.last_cookie);
        self.order.insert(cookie, name.clone());
        self.names.insert(name, Entry { ino, cookie });
    }

    fn remove(&mut self, name: &OsStr) {
        if let Some(entry) = self.names.remove(name) {
            self.order.remove(&entry.cookie);
        }
    }
}

impl Node {
    pub fn new(body: Body, perm: u16, uid: u32, gid: u32, charge: Charge) -> Node {
        let now = SystemTime::now();
        Node {
            nlink: if matches!(body, Body::Directory(_)) {
                2
            } else {
                1
            },
            body,
            perm,
            uid,
            gid,
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            lookups: AtomicU64::new(0),
            opens: AtomicU64::new(0),
            used_at: AtomicU64::new(0),
            ttl: Ttl::Default,
            _charge: charge,
        }
    }

    /// Have the node start out open, as one that `open(2)` creates does.
    pub fn opened(mut self) -> Node {
        *self.opens.get_mut() += 1;
        self
    }

    fn kind(&self) -> FileType {
        match &self.body {
            Body::File(_) | Body::Gone => FileType::RegularFile,
            Body::Directory(_) => FileType::Directory,
            Body::Symlink(_) => FileType::Symlink,
            Body::Special(kind, _) => *kind,
        }
    }

    fn is_directory(&self) -> bool {
        matches!(self.body, Body::Directory(_))
    }

    /// The attributes, and for how long the kernel may keep them. It changes most itself, and
    /// asks again after that, but not how much memory a file takes.
    pub fn attr(&self, ino: u64) -> (FileAttr, Duration) {
        let valid = match &self.body {
            Body::File(file) if !file.is_settled() => UNSETTLED_VALID,
            _ => VALID,
        };
        let (size, allocated) = match &self.body {
            Body::File(file) => (file.size(), file.allocated()),
            Body::Symlink(target) => (target.len() as u64, 0),
            Body::Directory(_) | Body::Special(..) | Body::Gone => (0, 0),
        };
        let attr = FileAttr {
            ino: INodeNo(ino),
            size,
            // The memory that it takes, so that du(1) shows what compression makes of a file
            blocks: allocated.div_ceil(512),
            atime: self.atime,
            mtime: self.mtime,
            ctime: self.ctime,
            crtime: self.crtime,
            kind: self.kind(),
            perm: self.perm,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: match self.body {
                Body::Special(_, rdev) => rdev,
                _ => 0,
            },
            blksize: 4096,
            flags: 0,
        };
        (attr, valid)
    }
}

impl Tree {
    pub fn new(root: Node) -> Tree {
        let mut tree = Tree {
            nodes: HashMap::from([(ROOT, root)]),
            last: ROOT,
            epoch: Instant::now(),
            has_ttls: false,
        };
        if let Ok(root) = tree.directory_mut(ROOT) {
            root.parent = ROOT;
        }
        tree
    }

    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    pub fn get(&self, ino: u64) -> Result<&Node, Errno> {
        match self.nodes.get(&ino).ok_or(Errno::ENOENT)? {
            // Has the kernel look the name up again
            Node {
                body: Body::Gone, ..
            } => Err(Errno::ESTALE),
            node => Ok(node),
        }
    }

    pub fn get_mut(&mut self, ino: u64) -> Result<&mut Node, Errno> {
        self.get(ino)?;
        self.nodes.get_mut(&ino).ok_or(Errno::ENOENT)
    }

    fn directory(&self, ino: u64) -> Result<&Directory, Errno> {
        match &self.get(ino)?.body {
            Body::Directory(directory) => Ok(directory),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn directory_mut(&mut self, ino: u64) -> Result<&mut Directory, Errno> {
        match &mut self.get_mut(ino)?.body {
            Body::Directory(directory) => Ok(directory),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn find(&self, parent: u64, name: &OsStr) -> Result<Option<u64>, Errno> {
        if name.len() > NAME_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        let entry = self.directory(parent)?.names.get(name);
        Ok(entry.map(|entry| entry.ino))
    }

    /// The attributes of what goes by a name, now one more time known to the kernel.
    pub fn lookup(&self, parent: u64, name: &OsStr) -> Result<(FileAttr, Duration), Errno> {
        let ino = self.find(parent, name)?.ok_or(Errno::ENOENT)?;
        self.known(ino)
    }

    fn known(&self, ino: u64) -> Result<(FileAttr, Duration), Errno> {
        let node = self.get(ino)?;
        node.lookups.fetch_add(1, Relaxed);
        Ok(node.attr(ino))
    }

    /// Returns the node if this was the last that was known of it. As with the other methods
    /// that return one, there can be much to free: drop it once the tree is unlocked.
    pub fn forget(&mut self, ino: u64, count: u64) -> Option<Node> {
        let node = self.nodes.get_mut(&ino)?;
        let lookups = node.lookups.get_mut();
        *lookups = lookups.saturating_sub(count);
        self.remove_if_gone(ino)
    }

    fn remove_if_gone(&mut self, ino: u64) -> Option<Node> {
        let node = self.nodes.get_mut(&ino)?;
        let gone = node.nlink == 0 && *node.lookups.get_mut() == 0 && ino != ROOT;
        if gone { self.nodes.remove(&ino) } else { None }
    }

    /// Name a new node.
    pub fn add(
        &mut self,
        parent: u64,
        name: &OsStr,
        mut node: Node,
    ) -> Result<(FileAttr, Duration), Errno> {
        if self.find(parent, name)?.is_some() {
            return Err(Errno::EEXIST);
        }
        let ino = self.last + 1;
        let directory = self.get_mut(parent)?;
        if directory.perm & S_ISGID != 0 {
            node.gid = directory.gid;
            if node.is_directory() {
                node.perm |= S_ISGID;
            }
        }
        if let Body::Directory(new) = &mut node.body {
            new.parent = parent;
            directory.nlink += 1;
        }
        *node.used_at.get_mut() = self.now().as_nanos() as u64;
        self.last = ino;
        self.nodes.insert(ino, node);
        self.directory_mut(parent)?.insert(name, ino);
        self.changed(parent)?;
        self.known(ino)
    }

    pub fn link(
        &mut self,
        ino: u64,
        parent: u64,
        name: &OsStr,
    ) -> Result<(FileAttr, Duration), Errno> {
        if self.find(parent, name)?.is_some() {
            return Err(Errno::EEXIST);
        }
        let node = self.get_mut(ino)?;
        if node.is_directory() {
            return Err(Errno::EPERM);
        }
        node.nlink += 1;
        node.ctime = SystemTime::now();
        self.directory_mut(parent)?.insert(name, ino);
        self.changed(parent)?;
        self.known(ino)
    }

    pub fn unlink(&mut self, parent: u64, name: &OsStr) -> Result<Option<Node>, Errno> {
        let ino = self.find(parent, name)?.ok_or(Errno::ENOENT)?;
        if self.get(ino)?.is_directory() {
            return Err(Errno::EISDIR);
        }
        self.remove(parent, name, ino)
    }

    pub fn rmdir(&mut self, parent: u64, name: &OsStr) -> Result<Option<Node>, Errno> {
        let ino = self.find(parent, name)?.ok_or(Errno::ENOENT)?;
        if !self.directory(ino)?.is_empty() {
            return Err(Errno::ENOTEMPTY);
        }
        self.remove(parent, name, ino)
    }

    fn remove(&mut self, parent: u64, name: &OsStr, ino: u64) -> Result<Option<Node>, Errno> {
        let node = self.get_mut(ino)?;
        node.ctime = SystemTime::now();
        if node.is_directory() {
            node.nlink = 0;
            self.get_mut(parent)?.nlink -= 1;
        } else {
            node.nlink -= 1;
        }
        self.directory_mut(parent)?.remove(name);
        self.changed(parent)?;
        Ok(self.remove_if_gone(ino))
    }

    pub fn rename(
        &mut self,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> Result<Option<Node>, Errno> {
        let ino = self.find(parent, name)?.ok_or(Errno::ENOENT)?;
        let target = self.find(new_parent, new_name)?;
        let mut replaced = None;
        if flags == RenameFlags::RENAME_EXCHANGE {
            let target = target.ok_or(Errno::ENOENT)?;
            self.rebind(parent, name, target)?;
            self.rebind(new_parent, new_name, ino)?;
            self.moved(target, new_parent, parent)?;
        } else if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return Err(Errno::EINVAL);
        } else {
            if let Some(target) = target {
                if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                    return Err(Errno::EEXIST);
                }
                if target == ino {
                    return Ok(None);
                }
                replaced = if self.get(ino)?.is_directory() {
                    self.rmdir(new_parent, new_name)?
                } else {
                    self.unlink(new_parent, new_name)?
                };
            }
            self.directory_mut(parent)?.remove(name);
            self.directory_mut(new_parent)?.insert(new_name, ino);
        }
        self.moved(ino, parent, new_parent)?;
        self.changed(parent)?;
        self.changed(new_parent)?;
        Ok(replaced)
    }

    /// Have an entry that exists name something else.
    fn rebind(&mut self, parent: u64, name: &OsStr, ino: u64) -> Result<(), Errno> {
        let names = &mut self.directory_mut(parent)?.names;
        names.get_mut(name).ok_or(Errno::ENOENT)?.ino = ino;
        Ok(())
    }

    fn moved(&mut self, ino: u64, from: u64, to: u64) -> Result<(), Errno> {
        let node = self.get_mut(ino)?;
        node.ctime = SystemTime::now();
        if let Body::Directory(directory) = &mut node.body {
            directory.parent = to;
            self.get_mut(from)?.nlink -= 1;
            self.get_mut(to)?.nlink += 1;
        }
        Ok(())
    }

    /// The contents of a node have changed.
    pub fn changed(&mut self, ino: u64) -> Result<(), Errno> {
        let node = self.get_mut(ino)?;
        node.mtime = SystemTime::now();
        node.ctime = node.mtime;
        Ok(())
    }

    /// The time that `used_at` has.
    pub fn now(&self) -> Duration {
        self.epoch.elapsed()
    }

    pub fn used(&self, ino: u64) -> Result<&Node, Errno> {
        let node = self.get(ino)?;
        node.used_at.store(self.now().as_nanos() as u64, Relaxed);
        Ok(node)
    }

    pub fn open(&self, ino: u64) -> Result<(), Errno> {
        self.used(ino)?.opens.fetch_add(1, Relaxed);
        Ok(())
    }

    pub fn close(&self, ino: u64) -> Result<&Node, Errno> {
        let node = self.used(ino)?;
        node.opens.fetch_sub(1, Relaxed);
        Ok(node)
    }

    pub fn ttl(&self, ino: u64) -> Result<Ttl, Errno> {
        let node = self.get(ino)?;
        matches!(node.body, Body::File(_))
            .then_some(node.ttl)
            .ok_or(Errno::EINVAL)
    }

    /// Give a file a ttl, which counts from now.
    pub fn set_ttl(&mut self, ino: u64, ttl: Ttl) -> Result<(), Errno> {
        self.ttl(ino)?;
        self.used(ino)?;
        self.get_mut(ino)?.ttl = ttl;
        self.has_ttls |= ttl != Ttl::Default;
        Ok(())
    }

    /// Whether a file has ever had a ttl of its own.
    pub fn has_ttls(&self) -> bool {
        self.has_ttls
    }

    /// The files that nobody has open, those first that have not been used for longest.
    pub fn idle(&self) -> Vec<Idle> {
        let mut idle = Vec::new();
        for (&ino, node) in &self.nodes {
            if let Body::File(file) = &node.body
                && node.opens.load(Relaxed) == 0
                && node.nlink > 0
            {
                idle.push(Idle {
                    ino,
                    used_at: Duration::from_nanos(node.used_at.load(Relaxed)),
                    ttl: node.ttl,
                    allocated: file.allocated(),
                });
            }
        }
        idle.sort_unstable_by_key(|file| file.used_at);
        idle
    }

    /// Remove files by all of their names, unless they have been used since they were listed.
    /// Returns the names, and what the files held, to be dropped once the tree is unlocked.
    pub fn remove_idle(&mut self, files: &[Idle]) -> (Vec<Removed>, Vec<Body>) {
        let is_idle = |file: &&Idle| {
            self.get(file.ino).is_ok_and(|node| {
                node.opens.load(Relaxed) == 0
                    && node.used_at.load(Relaxed) == file.used_at.as_nanos() as u64
            })
        };
        let files: HashMap<u64, &Idle> = files.iter().filter(is_idle).map(|f| (f.ino, f)).collect();
        let mut removed = Vec::new();
        for (&parent, node) in &self.nodes {
            let Body::Directory(directory) = &node.body else {
                continue;
            };
            for (name, entry) in &directory.names {
                if files.contains_key(&entry.ino) {
                    removed.push(Removed {
                        parent,
                        ino: entry.ino,
                        name: name.clone(),
                        path: self.path(parent).join(&**name),
                    });
                }
            }
        }
        for name in &removed {
            if let Ok(directory) = self.directory_mut(name.parent) {
                directory.remove(&name.name);
                let _ = self.changed(name.parent);
            }
        }
        let mut contents = Vec::new();
        for &ino in files.keys() {
            if let Ok(node) = self.get_mut(ino) {
                node.nlink = 0;
                contents.push(mem::replace(&mut node.body, Body::Gone));
            }
            self.remove_if_gone(ino);
        }
        (removed, contents)
    }

    /// The path of a directory from the root.
    fn path(&self, mut ino: u64) -> PathBuf {
        let mut names = Vec::new();
        while ino != ROOT
            && let Ok(directory) = self.directory(ino)
            && let Ok(parent) = self.directory(directory.parent)
            && let Some((name, _)) = parent.names.iter().find(|(_, entry)| entry.ino == ino)
        {
            names.push(&**name);
            ino = directory.parent;
        }
        names.into_iter().rev().collect()
    }

    /// Call `add` with the entries of a directory that come after the cookie `after`, until it
    /// returns true.
    pub fn list(
        &self,
        ino: u64,
        after: u64,
        mut add: impl FnMut(u64, u64, FileType, &OsStr) -> bool,
    ) -> Result<(), Errno> {
        let directory = self.directory(ino)?;
        let dots = [(DOT, ".", ino), (DOT_DOT, "..", directory.parent)];
        for (cookie, name, ino) in dots {
            if cookie > after && add(ino, cookie, FileType::Directory, OsStr::new(name)) {
                return Ok(());
            }
        }
        for (cookie, name) in directory.order.range(after.max(DOT_DOT) + 1..) {
            let ino = directory.names[name].ino;
            if add(ino, *cookie, self.get(ino)?.kind(), name) {
                break;
            }
        }
        Ok(())
    }
}
