//! The numbers of a mount: how `zstdmemfs stat` asks for them, and how it shows them.
//!
//! They are read with an `ioctl(2)` on the mount, so that no name in it is taken for them.

use std::fmt::{self, Write as _};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::priority::IoPriority;

macro_rules! stats {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
        pub struct Stats {
            $($(#[$doc])* pub $name: i64,)*
        }

        impl Stats {
            fn fields(&self) -> impl Iterator<Item = (&'static str, i64)> {
                [$((stringify!($name), self.$name),)*].into_iter()
            }
        }
    };
}

stats! {
    /// What the files hold, holes not counted
    raw_bytes,
    /// The memory that it takes, along with names and attributes
    allocated_bytes,
    /// How much it may take
    limit_bytes,
    /// The memory that the whole process takes
    resident_bytes,
    /// When files are removed for not being used, 0 being never
    ttl_seconds,
    retention_bytes,
    /// How many files have a ttl of their own instead
    own_ttl_files,
    /// What was removed for that since the mount
    removed_files,
    removed_bytes,
    files,
    directories,
    block_size,
    compressed_blocks,
    /// Blocks kept as they are, since compression did not make them smaller
    incompressible_blocks,
    /// Blocks being written, or waiting for the pool
    uncompressed_blocks,
    level,
    threads,
    nice,
    /// As `ioprio_get(2)` returns it
    ionice,
    /// What the pool has done since the mount
    compress_bytes_in,
    compress_bytes_out,
    compress_cpu_ns,
    /// What reads since the mount have needed
    decompressed_blocks,
    decompress_ns,
    cached_blocks,
}

/// Why an `ioctl(2)` has just failed.
pub fn ioctl_error() -> io::Error {
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOTTY) => not_ours(),
        _ => err,
    }
}

pub fn not_ours() -> io::Error {
    io::Error::other("not on a zstdmemfs of this version")
}

pub const IOCTL: libc::Ioctl = libc::_IOR::<Stats>(b'z' as u32, 1);

impl Stats {
    /// Ask the mount that `path` is in.
    pub fn of(path: &Path) -> io::Result<Stats> {
        let file = File::open(path)?;
        let mut stats = Stats::default();
        // SAFETY: the request is for a `Stats` to be written, which any bytes make a valid one
        if unsafe { libc::ioctl(file.as_raw_fd(), IOCTL, &mut stats) } == 0 {
            return Ok(stats);
        }
        Err(ioctl_error())
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: it is made of integers of one size, which leaves no padding
        unsafe { std::slice::from_raw_parts((&raw const *self).cast(), size_of::<Stats>()) }
    }

    pub fn ratio(&self) -> Option<f64> {
        (self.raw_bytes > 0).then(|| self.raw_bytes as f64 / self.allocated_bytes as f64)
    }

    pub fn to_json(self) -> String {
        let mut json = String::from("{");
        for (name, value) in self.fields() {
            let _ = write!(json, "\"{name}\": {value}, ");
        }
        let ratio = self
            .ratio()
            .map_or("null".into(), |ratio| format!("{ratio:.3}"));
        let _ = write!(json, "\"ratio\": {ratio}}}");
        json
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut line = |name: &str, value: String| writeln!(f, "{name:<13} {value}");
        let per = |a: i64, b: i64| if b > 0 { a as f64 / b as f64 } else { 0.0 };

        line("raw size", bytes(self.raw_bytes))?;
        line(
            "allocated",
            format!(
                "{} ({:.1}% of the {} limit)",
                bytes(self.allocated_bytes),
                100.0 * per(self.allocated_bytes, self.limit_bytes),
                bytes(self.limit_bytes)
            ),
        )?;
        let ratio = self
            .ratio()
            .map_or("-".into(), |ratio| format!("{ratio:.2}x"));
        line("ratio", ratio)?;
        line("process RSS", bytes(self.resident_bytes))?;
        line(
            "contents",
            format!("{} files, {} directories", self.files, self.directories),
        )?;
        let policy = match (self.ttl_seconds, self.retention_bytes) {
            (0, 0) => "all files".into(),
            (ttl, 0) => format!("files used in the last {}", duration(ttl)),
            (0, retention) => format!("files used last, up to {}", bytes(retention)),
            (ttl, retention) => format!(
                "files used in the last {}, up to {}",
                duration(ttl),
                bytes(retention)
            ),
        };
        let own_ttls = match self.own_ttl_files {
            0 => String::new(),
            1 => "; 1 file has a ttl of its own".into(),
            files => format!("; {files} files have a ttl of their own"),
        };
        let removed = match self.removed_files {
            0 => String::new(),
            files => format!("; removed {files} files of {}", bytes(self.removed_bytes)),
        };
        line("kept", policy + &own_ttls + &removed)?;
        line(
            "blocks",
            format!(
                "{} of {}: {} compressed, {} incompressible, {} not compressed yet",
                self.compressed_blocks + self.incompressible_blocks + self.uncompressed_blocks,
                bytes(self.block_size),
                self.compressed_blocks,
                self.incompressible_blocks,
                self.uncompressed_blocks
            ),
        )?;
        let level = match self.level {
            level @ ..0 => format!("--fast={}", -level),
            level => format!("--level={level}"),
        };
        line(
            "compression",
            format!(
                "{level}, {} threads, nice {}, ionice {}",
                self.threads,
                self.nice,
                IoPriority::from_raw(self.ionice as u16)
            ),
        )?;
        let rate = 1e9 * per(self.compress_bytes_in, self.compress_cpu_ns);
        line(
            "compressed",
            format!(
                "{} into {}, at {}/s per thread",
                bytes(self.compress_bytes_in),
                bytes(self.compress_bytes_out),
                bytes(rate as i64)
            ),
        )?;
        line(
            "decompressed",
            format!(
                "{} blocks, {:.0} µs each; {} more were at hand",
                self.decompressed_blocks,
                per(self.decompress_ns, self.decompressed_blocks) / 1e3,
                self.cached_blocks
            ),
        )
    }
}

pub fn bytes(bytes: i64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            let digits = if unit == "B" || value.fract() == 0.0 {
                0
            } else {
                1
            };
            return format!("{value:.digits$} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} TiB")
}

pub fn duration(seconds: i64) -> String {
    for (unit, length) in [("d", 86400), ("h", 3600), ("m", 60)] {
        if seconds % length == 0 {
            return format!("{}{unit}", seconds / length);
        }
    }
    format!("{seconds}s")
}

/// The resident memory of this process.
pub fn resident_bytes() -> io::Result<i64> {
    let statm = std::fs::read_to_string("/proc/self/statm")?;
    let pages = statm.split(' ').nth(1).and_then(|pages| pages.parse().ok());
    let pages: i64 = pages.ok_or_else(|| io::Error::other("cannot parse /proc/self/statm"))?;
    // SAFETY: takes no pointers
    Ok(pages * unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_well() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(128 << 10), "128 KiB");
        assert_eq!(bytes(3 << 29), "1.5 GiB");
        let stats = Stats {
            raw_bytes: 700,
            allocated_bytes: 100,
            ..Stats::default()
        };
        assert!(stats.to_string().contains("ratio         7.00x\n"));
        assert!(stats.to_json().starts_with("{\"raw_bytes\": 700, "));
        assert!(stats.to_json().ends_with(", \"ratio\": 7.000}"));
        assert!(Stats::default().to_json().ends_with("\"ratio\": null}"));
    }
}
