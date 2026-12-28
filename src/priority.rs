//! `nice` and `ionice` for a single thread.

use std::fmt;
use std::io;
use std::str::FromStr;

/// What is `None` is left as the process has it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Priority {
    pub nice: Option<i32>,
    pub io: Option<IoPriority>,
}

/// An I/O priority as `ioprio_set(2)` takes it: the class in the top 3 bits, the level below.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IoPriority(u16);

const CLASSES: [&str; 4] = ["none", "realtime", "best-effort", "idle"];
const CLASS_SHIFT: u16 = 13;
const IOPRIO_WHO_PROCESS: libc::c_int = 1;

impl Priority {
    /// Give the calling thread this priority. Linux has both per thread, 0 being the caller.
    pub fn apply(self) -> io::Result<()> {
        if let Some(nice) = self.nice {
            // SAFETY: takes no pointers
            let result = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) };
            if result != 0 {
                return Err(context(format!("cannot set nice {nice}")));
            }
        }
        if let Some(io) = self.io {
            let value = libc::c_int::from(io.0);
            // SAFETY: takes no pointers
            let result =
                unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, value) };
            if result != 0 {
                return Err(context(format!("cannot set ionice {io}")));
            }
        }
        Ok(())
    }

    /// The priority that the calling thread has.
    pub fn current() -> io::Result<Priority> {
        // SAFETY: neither takes pointers. getpriority() can return -1 as a value
        let (nice, io) = unsafe {
            *libc::__errno_location() = 0;
            (
                libc::getpriority(libc::PRIO_PROCESS, 0),
                libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0),
            )
        };
        if io < 0 {
            return Err(context("cannot read the I/O priority".to_string()));
        }
        Ok(Priority {
            nice: Some(nice),
            io: Some(IoPriority(io as u16)),
        })
    }
}

fn context(what: String) -> io::Error {
    let err = io::Error::last_os_error();
    io::Error::new(err.kind(), format!("{what}: {err}"))
}

impl IoPriority {
    pub fn from_raw(value: u16) -> IoPriority {
        IoPriority(value)
    }

    pub fn to_raw(self) -> u16 {
        self.0
    }
}

impl FromStr for IoPriority {
    type Err = String;

    /// Takes `CLASS[:LEVEL]`, with the names and numbers that `ionice(1)` has for a class.
    fn from_str(text: &str) -> Result<IoPriority, String> {
        let (class, level) = match text.split_once(':') {
            Some((class, level)) => (class, Some(level)),
            None => (text, None),
        };
        let class = CLASSES
            .iter()
            .position(|name| *name == class)
            .or_else(|| class.parse().ok().filter(|class| *class < CLASSES.len()))
            .ok_or("the class is one of realtime, best-effort and idle")?;
        let has_levels = matches!(CLASSES[class], "realtime" | "best-effort");
        let level = match level {
            Some(_) if !has_levels => return Err(format!("{} has no levels", CLASSES[class])),
            Some(level) => level
                .parse()
                .ok()
                .filter(|level| *level < 8)
                .ok_or("the level is 0 (highest) to 7 (lowest)")?,
            None if has_levels => 4,
            None => 0,
        };
        Ok(IoPriority((class as u16) << CLASS_SHIFT | level))
    }
}

impl fmt::Display for IoPriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = self.0 & 7;
        match CLASSES.get(usize::from(self.0 >> CLASS_SHIFT)) {
            Some(class @ (&"realtime" | &"best-effort")) => write!(f, "{class}:{level}"),
            Some(class) => f.write_str(class),
            None => write!(f, "{:#x}", self.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_priorities_parse_as_ionice_has_them() {
        let parse = |text: &str| text.parse::<IoPriority>().map(|io| io.to_string());
        assert_eq!(parse("idle").unwrap(), "idle");
        assert_eq!(parse("3").unwrap(), "idle");
        assert_eq!(parse("best-effort").unwrap(), "best-effort:4");
        assert_eq!(parse("2:7").unwrap(), "best-effort:7");
        assert_eq!(parse("realtime:0").unwrap(), "realtime:0");
        for wrong in ["", "4", "idle:1", "best-effort:8", "best-effort:", "fast"] {
            assert!(parse(wrong).is_err(), "{wrong:?} parses");
        }
    }
}
