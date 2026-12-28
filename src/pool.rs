//! The compression backend: a pool of threads, with a priority of their own.
//!
//! All compression happens here and nowhere else, so that `--nice` and `--ionice` cover all of
//! it and leave the threads that answer the kernel alone.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::thread;

use parking_lot::{Condvar, Mutex};

use crate::priority::Priority;

type Job = Box<dyn FnOnce(&mut Compressor) + Send>;
type Callback = Box<dyn FnOnce() + Send>;

pub struct Pool {
    shared: Arc<Shared>,
    threads: usize,
    priority: Priority,
}

struct Shared {
    queue: Mutex<Queue>,
    work: Condvar,
    totals: Totals,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    running: usize,
    /// What to call once no more than this many jobs are left
    waiting: Vec<(usize, Callback)>,
    closed: bool,
}

impl Queue {
    fn pending(&self) -> usize {
        self.jobs.len() + self.running
    }
}

/// What the pool has done since it started.
#[derive(Default)]
pub struct Totals {
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub cpu_ns: AtomicU64,
}

impl Pool {
    /// Start the threads. Fails if they cannot have the priority asked for.
    pub fn new(threads: usize, level: i32, priority: Priority) -> io::Result<Pool> {
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            work: Condvar::new(),
            totals: Totals::default(),
        });
        // Dropping the pool, as an early return does, stops the threads that did start
        let mut pool = Pool {
            shared,
            threads,
            priority,
        };
        let (started, results) = mpsc::channel();
        for i in 0..threads {
            let (shared, started) = (pool.shared.clone(), started.clone());
            thread::Builder::new()
                .name(format!("compress-{i}"))
                .spawn(move || {
                    let ready = priority
                        .apply()
                        .and_then(|()| Ok((Compressor::new(level)?, Priority::current()?)));
                    match ready {
                        Ok((compressor, priority)) => {
                            let _ = started.send(Ok(priority));
                            shared.run(compressor);
                        }
                        Err(err) => drop(started.send(Err(err))),
                    }
                })?;
        }
        for result in results.iter().take(threads) {
            pool.priority = result?;
        }
        Ok(pool)
    }

    pub fn submit(&self, job: impl FnOnce(&mut Compressor) + Send + 'static) {
        self.shared.queue.lock().jobs.push_back(Box::new(job));
        self.shared.work.notify_one();
    }

    /// Call `then` once no more than `pending` jobs are left: at once, or later on a thread of
    /// the pool. This is how writers are held back without blocking a thread that serves
    /// others.
    pub fn when_down_to(&self, pending: usize, then: impl FnOnce() + Send + 'static) {
        let mut queue = self.shared.queue.lock();
        if queue.pending() > pending {
            queue.waiting.push((pending, Box::new(then)));
        } else {
            drop(queue);
            then();
        }
    }

    /// How many jobs may be pending before writers are to wait: enough for every thread to
    /// find the next one ready, few enough that they take little memory.
    pub fn backlog(&self) -> usize {
        self.threads * 8
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    /// The priority that the threads run with.
    pub fn priority(&self) -> Priority {
        self.priority
    }

    pub fn totals(&self) -> &Totals {
        &self.shared.totals
    }
}

impl Drop for Pool {
    /// Has the threads stop once the queue is empty. They are not waited for: a job can hold
    /// the last reference to what owns the pool, which is then dropped on one of them.
    fn drop(&mut self) {
        self.shared.queue.lock().closed = true;
        self.shared.work.notify_all();
    }
}

impl Shared {
    fn run(&self, mut compressor: Compressor) {
        let mut queue = self.queue.lock();
        loop {
            if let Some(job) = queue.jobs.pop_front() {
                queue.running += 1;
                drop(queue);
                job(&mut compressor);
                compressor.report(&self.totals);
                queue = self.queue.lock();
                queue.running -= 1;
                let left = queue.pending();
                let ready: Vec<_> = queue
                    .waiting
                    .extract_if(.., |(pending, _)| left <= *pending)
                    .collect();
                if !ready.is_empty() {
                    drop(queue);
                    ready.into_iter().for_each(|(_, then)| then());
                    queue = self.queue.lock();
                }
            } else if queue.closed {
                return;
            } else {
                self.work.wait(&mut queue);
            }
        }
    }
}

/// A thread's compression context, and the buffer it compresses into.
pub struct Compressor {
    context: zstd::bulk::Compressor<'static>,
    output: Vec<u8>,
    done: (u64, u64),
    cpu_ns: u64,
}

impl Compressor {
    pub fn new(level: i32) -> io::Result<Compressor> {
        Ok(Compressor {
            context: zstd::bulk::Compressor::new(level)?,
            output: Vec::new(),
            done: (0, 0),
            cpu_ns: thread_cpu_ns(),
        })
    }

    /// Compress a block. `None` if that saves too little to be worth decompressing it later.
    pub fn compress(&mut self, raw: &[u8]) -> io::Result<Option<&[u8]>> {
        self.output.clear();
        self.output
            .reserve(zstd::zstd_safe::compress_bound(raw.len()));
        let len = self.context.compress_to_buffer(raw, &mut self.output)?;
        let worth_it = len < raw.len() - raw.len() / 16;
        self.done.0 += raw.len() as u64;
        self.done.1 += if worth_it { len } else { raw.len() } as u64;
        Ok(worth_it.then_some(&self.output))
    }

    fn report(&mut self, totals: &Totals) {
        let now = thread_cpu_ns();
        totals.cpu_ns.fetch_add(now - self.cpu_ns, Relaxed);
        self.cpu_ns = now;
        let (bytes_in, bytes_out) = std::mem::take(&mut self.done);
        totals.bytes_in.fetch_add(bytes_in, Relaxed);
        totals.bytes_out.fetch_add(bytes_out, Relaxed);
    }
}

/// CPU time of this thread. Unlike the time that passes, it says how fast compression is even
/// where a low priority leaves the thread waiting.
fn thread_cpu_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for the call to write to
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn waits_for_the_queue_to_drain() {
        let pool = Pool::new(4, -1, Priority::default()).unwrap();
        let done = Arc::new(AtomicUsize::new(0));
        for _ in 0..100 {
            let done = done.clone();
            pool.submit(move |_| {
                thread::sleep(std::time::Duration::from_millis(1));
                done.fetch_add(1, Relaxed);
            });
        }
        let (send, receive) = mpsc::channel();
        let (seen, half) = (done.clone(), send.clone());
        pool.when_down_to(50, move || half.send((50, seen.load(Relaxed))).unwrap());
        let seen = done.clone();
        pool.when_down_to(0, move || send.send((100, seen.load(Relaxed))).unwrap());
        for (at_least, seen) in receive.iter().take(2) {
            assert!(seen >= at_least, "{seen} jobs done, not {at_least}");
        }
    }

    #[test]
    fn threads_run_with_the_priority_asked_for() {
        let asked = Priority {
            nice: Some(7),
            io: Some("best-effort:6".parse().unwrap()),
        };
        let pool = Pool::new(2, -1, asked).unwrap();
        assert_eq!(pool.priority(), asked);
        // This thread is left as it was
        assert_ne!(Priority::current().unwrap(), asked);
    }
}
