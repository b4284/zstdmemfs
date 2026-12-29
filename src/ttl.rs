//! How long files are kept: what `zstdmemfs ttl` shows and sets for each.
//!
//! Like the numbers of a mount, this goes through an `ioctl(2)`. It is one on the directory that
//! has the file, as opening the file itself would count as using it.

use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use crate::stats;

/// How long a file may go unused before it is removed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Ttl {
    /// As long as `--ttl` says for all files that have none of their own
    #[default]
    Default,
    Never,
    After(Duration),
}

impl Ttl {
    pub fn or(self, default: Option<Duration>) -> Option<Duration> {
        match self {
            Ttl::Default => default,
            Ttl::Never => None,
            Ttl::After(ttl) => Some(ttl),
        }
    }

    fn to_raw(self) -> i64 {
        match self {
            Ttl::Default => 0,
            Ttl::Never => -1,
            Ttl::After(ttl) => ttl.as_secs() as i64,
        }
    }

    fn from_raw(raw: i64) -> Ttl {
        match raw {
            0 => Ttl::Default,
            ..0 => Ttl::Never,
            seconds => Ttl::After(Duration::from_secs(seconds as u64)),
        }
    }
}

impl From<Option<Duration>> for Ttl {
    fn from(ttl: Option<Duration>) -> Ttl {
        ttl.map_or(Ttl::Never, Ttl::After)
    }
}

/// What is asked of the mount, and answered by it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Request {
    pub ino: u64,
    ttl: i64,
    default: i64,
}

pub const GET: libc::Ioctl = libc::_IOWR::<Request>(b'z' as u32, 2);
pub const SET: libc::Ioctl = libc::_IOW::<Request>(b'z' as u32, 3);

impl Request {
    fn new(ttl: Ttl) -> Request {
        Request {
            ino: 0,
            ttl: ttl.to_raw(),
            default: 0,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Request> {
        let &[ino, ttl, default] = bytes.as_chunks().0 else {
            return None;
        };
        Some(Request {
            ino: u64::from_ne_bytes(ino),
            ttl: i64::from_ne_bytes(ttl),
            default: i64::from_ne_bytes(default),
        })
    }

    pub fn ttl(&self) -> Ttl {
        Ttl::from_raw(self.ttl)
    }

    pub fn answer(ttl: Ttl, default: Option<Duration>) -> [u8; size_of::<Request>()] {
        let mut answer = [0; size_of::<Request>()];
        let words = [0, ttl.to_raw(), Ttl::from(default).to_raw()];
        for (bytes, word) in answer.as_chunks_mut().0.iter_mut().zip(words) {
            *bytes = word.to_ne_bytes();
        }
        answer
    }

    fn send(mut self, path: &Path, request: libc::Ioctl) -> io::Result<Request> {
        let path = path.canonicalize()?;
        let file = path.metadata()?;
        if !file.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let directory = File::open(path.parent().unwrap_or(&path))?;
        // The number of a file says nothing on another file system
        if directory.metadata()?.dev() != file.dev() {
            return Err(stats::not_ours());
        }
        self.ino = file.ino();
        // SAFETY: both requests are for a `Request`, which any bytes make a valid one
        if unsafe { libc::ioctl(directory.as_raw_fd(), request, &mut self) } == 0 {
            return Ok(self);
        }
        Err(stats::ioctl_error())
    }
}

/// The ttl of a file, as it is shown.
pub struct Shown(Request);

impl Shown {
    pub fn of(path: &Path) -> io::Result<Shown> {
        Request::new(Ttl::Default).send(path, GET).map(Shown)
    }
}

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (ttl, note) = match self.0.ttl() {
            Ttl::Default => (Ttl::from_raw(self.0.default), " (default)"),
            own => (own, ""),
        };
        match ttl {
            Ttl::After(ttl) => write!(f, "{}{note}", stats::duration(ttl.as_secs() as i64)),
            _ => write!(f, "never{note}"),
        }
    }
}

pub fn set(path: &Path, ttl: Ttl) -> io::Result<()> {
    Request::new(ttl).send(path, SET).map(drop)
}
