//! Staying behind when the command that started this returns, as other file systems do that
//! are mounted from a shell.

use std::ffi::CString;
use std::fmt;
use std::fs::File;
use std::io::{self, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Whether messages go to the system log, there being nobody left to read standard error.
static IN_BACKGROUND: AtomicBool = AtomicBool::new(false);

/// A daemon that has not started yet, with the command that waits for it to.
pub struct Starting {
    command: PipeWriter,
}

impl Starting {
    /// Go on in a process of its own. The one that calls this never returns: it exits once the
    /// other is `ready`, or fails if that ends before it is.
    ///
    /// To be called while there is one thread, as no other would go on.
    pub fn fork() -> io::Result<Starting> {
        let (mut daemon, command) = io::pipe()?;
        // SAFETY: with no other thread, there is none that could hold a lock
        match unsafe { libc::fork() } {
            -1 => Err(io::Error::last_os_error()),
            0 => {
                // Closing the terminal or pressing Ctrl-C in it is not meant for this any more
                // SAFETY: takes no pointers
                if unsafe { libc::setsid() } == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Starting { command })
            }
            pid => {
                drop(command);
                if daemon.read_exact(&mut [0]).is_ok() {
                    std::process::exit(0);
                }
                let mut status = 0;
                // SAFETY: `status` is valid for the call to write to
                unsafe { libc::waitpid(pid, &mut status, 0) };
                // It has said what is wrong, unless it had no chance to
                let status = ExitStatus::from_raw(status);
                if status.signal().is_some() {
                    log(format_args!("cannot start: {status}"));
                }
                std::process::exit(1);
            }
        }
    }

    /// Let the command return, and keep nothing that belongs to whoever called it.
    pub fn ready(mut self) -> io::Result<()> {
        std::env::set_current_dir("/")?;
        let null = File::options().read(true).write(true).open("/dev/null")?;
        for stream in 0..=2 {
            // SAFETY: takes no pointers
            if unsafe { libc::dup2(null.as_raw_fd(), stream) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: the name is there for good
        unsafe { libc::openlog(c"zstdmemfs".as_ptr(), libc::LOG_PID, libc::LOG_DAEMON) };
        IN_BACKGROUND.store(true, Relaxed);
        std::panic::set_hook(Box::new(|panic| log(format_args!("{panic}"))));
        self.command.write_all(&[0])
    }
}

/// Say something on standard error, or in the system log if this runs in the background.
pub fn log(message: fmt::Arguments<'_>) {
    if !IN_BACKGROUND.load(Relaxed) {
        eprintln!("zstdmemfs: {message}");
    } else if let Ok(message) = CString::new(message.to_string()) {
        // SAFETY: both are strings, and the first has the second taken as it is
        unsafe { libc::syslog(libc::LOG_NOTICE, c"%s".as_ptr(), message.as_ptr()) };
    }
}
