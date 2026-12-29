//! An in-memory file system that keeps its contents zstd-compressed.

mod codec;
mod daemon;
mod device;
mod file;
mod fs;
mod housekeeper;
mod pool;
mod priority;
mod stats;
mod store;
mod tree;
mod ttl;

use std::io;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use clap::{Args, Parser};
use fuser::{Config, MountOption, Session, SessionACL, SessionUnmounter};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::codec::Compressor;
use crate::daemon::{Starting, log};
use crate::fs::ZstdMemFs;
use crate::housekeeper::Policy;
use crate::pool::Pool;
use crate::priority::{IoPriority, Priority};
use crate::stats::Stats;
use crate::store::Store;
use crate::ttl::Ttl;

/// An in-memory file system that keeps its contents zstd-compressed.
///
/// Files are compressed in blocks, each by itself: reading anywhere in a file decompresses the
/// blocks that are read and no others.
#[derive(Parser)]
#[command(version)]
enum Command {
    Mount(Mount),
    Stat(Stat),
    Ttl(TtlOf),
}

/// Mount a new, empty file system, and serve it until it is unmounted
///
/// Returns once it is mounted, and serves it from the background. SIGINT and SIGTERM unmount, as
/// umount(8) does. The contents are then gone.
#[derive(Args)]
struct Mount {
    /// The directory to mount on. The root of the file system takes its owner and mode
    mountpoint: PathBuf,

    /// The most memory that contents may take, after compression: a number of bytes, with K, M,
    /// G or T for a larger unit, or a percentage of all memory
    #[arg(long, value_name = "SIZE", default_value = "50%", value_parser = parse_limit)]
    size: u64,

    /// Remove files that have been neither open nor touched for this long: a number of seconds,
    /// or with m, h or d of a larger unit. A file can have a ttl of its own instead, which
    /// `zstdmemfs ttl` sets [default: never]
    #[arg(long, value_name = "TIME", value_parser = parse_ttl)]
    ttl: Option<Duration>,

    /// Once contents take more memory than this, remove the files not used for longest until
    /// they no longer do. Files that are open stay, as does the one closed last [default: never]
    #[arg(long, value_name = "SIZE", value_parser = parse_limit)]
    retention: Option<u64>,

    /// Compress fast, and with a higher N faster yet but less. This is the default, with an N of
    /// 1
    #[arg(long, value_name = "N", num_args = 0..=1, require_equals = true)]
    #[arg(default_missing_value = "1", conflicts_with = "level")]
    #[arg(value_parser = clap::value_parser!(i32).range(1..=131072))]
    fast: Option<i32>,

    /// Compress with one of the regular levels of zstd instead
    #[arg(long, short, value_name = "N", value_parser = clap::value_parser!(i32).range(1..=22))]
    level: Option<i32>,

    /// How much to compress at a time: a power of two from 4K to 4M. Larger blocks compress
    /// better, smaller ones are faster to seek to
    #[arg(long, value_name = "SIZE", default_value = "128K", value_parser = parse_block_size)]
    block_size: usize,

    /// How many threads compress [default: one for each CPU]
    #[arg(long, short = 'T', value_name = "N")]
    #[arg(value_parser = clap::value_parser!(u16).range(1..=1024))]
    threads: Option<u16>,

    /// The nice value of the threads that compress, as nice(1) takes it. They would otherwise
    /// keep the one thread that serves requests waiting for the CPU [default: 5 more than that
    /// thread has]
    #[arg(long, value_name = "N", allow_negative_numbers = true)]
    #[arg(value_parser = clap::value_parser!(i32).range(-20..=19))]
    nice: Option<i32>,

    /// The I/O priority of the threads that compress, as ionice(1) has it: idle,
    /// best-effort[:LEVEL] or realtime[:LEVEL]. They do no I/O but for memory that is swapped
    /// out
    #[arg(long, value_name = "CLASS[:LEVEL]")]
    ionice: Option<IoPriority>,

    /// Let other users in, as far as the permissions of files do
    #[arg(long)]
    allow_other: bool,

    /// Do not return but serve from the foreground, as a service manager wants it. Messages go
    /// to standard error rather than to the system log
    #[arg(long, short)]
    foreground: bool,
}

/// Show how much a mounted file system holds, and in how much memory
#[derive(Args)]
struct Stat {
    /// The mount point, or anything in it
    path: PathBuf,

    /// Print JSON, with sizes in bytes
    #[arg(long)]
    json: bool,
}

/// Show or set how long files are kept once they are no longer used
///
/// A file keeps its ttl when it is renamed or written to again. One that is open is never
/// removed.
#[derive(Args)]
struct TtlOf {
    /// Files on a mounted file system
    #[arg(required = true, value_name = "FILE")]
    files: Vec<PathBuf>,

    /// Remove the files once they have been neither open nor touched for this long from now on: a
    /// number of seconds, or with m, h or d of a larger unit. It can also be `never`, or
    /// `default` for the --ttl of the mount. Only their owner and root may set it
    #[arg(long, value_name = "TIME", value_parser = parse_file_ttl)]
    set: Option<Ttl>,
}

fn main() -> ExitCode {
    let ok = match Command::parse() {
        Command::Mount(args) => explain(&args.mountpoint, mount(&args)),
        Command::Stat(args) => explain(&args.path, stat(&args)),
        Command::Ttl(args) => {
            let failed = |file: &&PathBuf| !explain(file, ttl_of(file, args.set));
            args.files.iter().filter(failed).count() == 0
        }
    };
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Say what went wrong with `path`, if anything did. Returns whether all went well.
fn explain(path: &Path, result: io::Result<()>) -> bool {
    if let Err(err) = &result {
        log(format_args!("{}: {err}", path.display()));
    }
    result.is_ok()
}

fn ttl_of(file: &Path, set: Option<Ttl>) -> io::Result<()> {
    match set {
        Some(ttl) => ttl::set(file, ttl),
        None => {
            println!("{}: {}", file.display(), ttl::Shown::of(file)?);
            Ok(())
        }
    }
}

fn stat(args: &Stat) -> io::Result<()> {
    let stats = Stats::of(&args.path)?;
    if args.json {
        println!("{}", stats.to_json());
    } else {
        print!("{stats}");
    }
    Ok(())
}

fn mount(args: &Mount) -> io::Result<()> {
    let mountpoint = args.mountpoint.canonicalize()?;
    let root = std::fs::metadata(&mountpoint)?;
    if !root.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    if args
        .retention
        .is_some_and(|retention| retention > args.size)
    {
        return Err(io::Error::other("--retention is larger than --size"));
    }
    let starting = if args.foreground {
        None
    } else {
        Some(Starting::fork()?)
    };
    store::tune_allocator();
    let cpus = thread::available_parallelism()?.get();
    let threads = args.threads.map_or(cpus, usize::from);
    let level = args.level.unwrap_or(-args.fast.unwrap_or(1));
    let own_nice = Priority::current()?.nice.unwrap_or_default();
    let priority = Priority {
        nice: Some(args.nice.unwrap_or((own_nice + 5).min(19))),
        io: args.ionice,
    };
    let compressors = Pool::new("compress", threads, priority, move || {
        Compressor::new(level)
    })?;
    let store = Store::new(args.block_size, args.size, compressors)?;

    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("zstdmemfs".into()),
        MountOption::Subtype("zstdmemfs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
    ];
    if args.allow_other {
        config.acl = SessionACL::All;
    }
    let signals = Signals::new([SIGHUP, SIGINT, SIGTERM])?;
    let policy = Policy {
        ttl: args.ttl,
        retention: args.retention,
    };
    let fs = ZstdMemFs::new(store, level, policy, &root);
    let (housekeeper, device) = (fs.housekeeper(), fs.device());
    let mut session = Session::new(fs, &mountpoint, &config)?;
    device.open(session.as_fd())?;
    let notifier = session.notifier();
    thread::Builder::new()
        .name("housekeeper".into())
        .spawn(move || housekeeper.run(&notifier))?;
    let unmounter = session.unmount_callable();
    thread::spawn(move || unmount_on_signal(signals, unmounter, &mountpoint));
    match starting {
        Some(starting) => starting.ready()?,
        None => notify_ready()?,
    }
    session.run()
}

fn unmount_on_signal(mut signals: Signals, mut unmounter: SessionUnmounter, mountpoint: &Path) {
    for _ in signals.forever() {
        if let Err(err) = unmounter.unmount() {
            log(format_args!(
                "{}: cannot unmount: {err}",
                mountpoint.display()
            ));
            continue;
        }
        // That ends the session, and with it the process, unless files are still open. They
        // are not waited for: nobody can open more, and a service should stop when told to
        thread::sleep(Duration::from_secs(2));
        log(format_args!(
            "{}: exiting with files open",
            mountpoint.display()
        ));
        std::process::exit(0);
    }
}

/// Tell systemd that the file system is mounted, if that is what started this: see
/// `sd_notify(3)`. Until then, what is written goes to the directory below.
fn notify_ready() -> io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    let address = match path.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(&path)?,
    };
    UnixDatagram::unbound()?.send_to_addr(b"READY=1", &address)?;
    Ok(())
}

fn parse_size(text: &str) -> Result<u64, String> {
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let shift = match text[digits.len()..].to_ascii_uppercase().as_str() {
        "" => 0,
        "K" | "KB" | "KIB" => 10,
        "M" | "MB" | "MIB" => 20,
        "G" | "GB" | "GIB" => 30,
        "T" | "TB" | "TIB" => 40,
        unit => return Err(format!("{unit:?} is no unit of size")),
    };
    let number: u64 = digits.parse().map_err(|_| "not a number".to_string())?;
    number
        .checked_mul(1 << shift)
        .ok_or_else(|| "too large".to_string())
}

fn parse_limit(text: &str) -> Result<u64, String> {
    let limit = match text.strip_suffix('%') {
        Some(percent) => {
            let percent: u64 = percent.parse().map_err(|_| "not a number".to_string())?;
            // SAFETY: takes no pointers
            let memory = unsafe {
                libc::sysconf(libc::_SC_PHYS_PAGES) as u64
                    * libc::sysconf(libc::_SC_PAGESIZE) as u64
            };
            (memory / 100).checked_mul(percent).ok_or("too large")?
        }
        None => parse_size(text)?,
    };
    // Sizes are shown as signed numbers
    if limit == 0 || i64::try_from(limit).is_err() {
        return Err("too small or too large".to_string());
    }
    Ok(limit)
}

fn parse_ttl(text: &str) -> Result<Duration, String> {
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = match &text[digits.len()..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        unit => return Err(format!("{unit:?} is no unit of time")),
    };
    let number: u32 = digits.parse().map_err(|_| "not a number".to_string())?;
    if number == 0 {
        return Err("too short".to_string());
    }
    Ok(Duration::from_secs(u64::from(number) * unit))
}

fn parse_file_ttl(text: &str) -> Result<Ttl, String> {
    match text {
        "never" => Ok(Ttl::Never),
        "default" => Ok(Ttl::Default),
        _ => parse_ttl(text).map(Ttl::After),
    }
}

fn parse_block_size(text: &str) -> Result<usize, String> {
    let size = parse_size(text)?;
    if !size.is_power_of_two() || !(4096..=store::MAX_BLOCK_SIZE as u64).contains(&size) {
        return Err("not a power of two from 4K to 4M".to_string());
    }
    Ok(size as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        use clap::CommandFactory;
        Command::command().debug_assert();
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_limit("1000"), Ok(1000));
        assert_eq!(parse_limit("4G"), Ok(4 << 30));
        assert_eq!(parse_limit("16MiB"), Ok(16 << 20));
        assert!(parse_limit("50%").unwrap() > 1 << 20);
        assert_eq!(parse_block_size("64k"), Ok(64 << 10));
        for wrong in ["", "G", "0", "1.5G", "-1", "99999999T", "10X", "0%"] {
            assert!(parse_limit(wrong).is_err(), "{wrong:?} parses");
        }
        for wrong in ["100K", "2K", "8M"] {
            assert!(parse_block_size(wrong).is_err(), "{wrong:?} parses");
        }
    }

    #[test]
    fn times_parse() {
        let seconds = |text| parse_ttl(text).map(|ttl| ttl.as_secs());
        assert_eq!(seconds("90"), Ok(90));
        assert_eq!(seconds("30m"), Ok(1800));
        assert_eq!(seconds("7d"), Ok(604_800));
        for wrong in ["", "0", "0h", "h", "2w", "-1", "1.5h"] {
            assert!(parse_ttl(wrong).is_err(), "{wrong:?} parses");
        }
        assert_eq!(parse_file_ttl("never"), Ok(Ttl::Never));
        assert_eq!(parse_file_ttl("default"), Ok(Ttl::Default));
        assert_eq!(
            parse_file_ttl("2m"),
            Ok(Ttl::After(Duration::from_secs(120)))
        );
        assert!(parse_file_ttl("Never").is_err());
    }
}
