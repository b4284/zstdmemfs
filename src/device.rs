//! Where the requests of the kernel come in, and how to be there for the next.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

/// How long to watch for the next request, which is long enough for a program that goes from one
/// file to the next to send it
const LINGER: Duration = Duration::from_micros(50);

/// How many requests to take for coming from more than one program at a time after one had to wait
const CROWD: u32 = 16;

#[derive(Default)]
pub struct Device {
    device: OnceLock<OwnedFd>,
    lingers: AtomicBool,
    crowd: AtomicU32,
}

/// Watches for the next request when dropped.
pub struct Linger<'a>(&'a Device);

impl Device {
    /// To be called once there is a device. Until then, no request is known to wait.
    pub fn open(&self, device: BorrowedFd<'_>) -> io::Result<()> {
        // With one CPU, whoever is to send the next request would have to wait for this
        let lingers = thread::available_parallelism()?.get() > 1;
        self.lingers.store(lingers, Relaxed);
        let _ = self.device.set(device.try_clone_to_owned()?);
        Ok(())
    }

    /// Whether another request has come in.
    fn has_request(&self) -> bool {
        let Some(device) = self.device.get() else {
            return false;
        };
        let mut device = libc::pollfd {
            fd: device.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `device` is valid for the call to write to
        unsafe { libc::poll(&mut device, 1, 0) != 0 }
    }

    /// Whether other requests are likely to come in while this one is being answered. If not, the
    /// thread that serves them can do what takes long itself, which is faster than to wake
    /// another for it.
    pub fn is_crowded(&self) -> bool {
        self.notice_crowd();
        let crowd = self.crowd.load(Relaxed);
        self.crowd.store(crowd.saturating_sub(1), Relaxed);
        crowd > 0
    }

    /// To be called before an answer that took long. A request that waits by then comes from
    /// another program, or it would not have been sent yet.
    pub fn notice_crowd(&self) {
        if self.has_request() {
            self.crowd.store(CROWD, Relaxed);
        }
    }

    /// Have the thread that serves requests stay awake for a moment once this one is answered.
    ///
    /// A program that copies many small files, or looks at them, waits for one answer after the
    /// other, each of which takes a few microseconds to find. Going to sleep in between and being
    /// woken up on another CPU takes longer than that. It is not worth it where an answer takes
    /// long anyway, or leaves work to others who need the CPU.
    pub fn linger(&self) -> Linger<'_> {
        Linger(self)
    }
}

impl Drop for Linger<'_> {
    fn drop(&mut self) {
        if self.0.lingers.load(Relaxed) {
            let start = Instant::now();
            while !self.0.has_request() && start.elapsed() < LINGER {
                std::hint::spin_loop();
            }
        }
    }
}
