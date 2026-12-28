//! Threads that work through a queue.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;

use parking_lot::{Condvar, Mutex};

use crate::priority::Priority;

/// A pool in which each thread has a `T` of its own, for jobs to work with.
pub struct Pool<T> {
    shared: Arc<Shared<T>>,
    threads: usize,
    priority: Priority,
}

struct Shared<T> {
    queue: Mutex<Queue<T>>,
    work: Condvar,
}

struct Queue<T> {
    jobs: VecDeque<Job<T>>,
    running: usize,
    /// What to call once no more than this many jobs are left
    waiting: Vec<(usize, Callback)>,
    closed: bool,
}

type Job<T> = Box<dyn FnOnce(&mut T) + Send>;
type Callback = Box<dyn FnOnce() + Send>;

impl<T> Queue<T> {
    fn pending(&self) -> usize {
        self.jobs.len() + self.running
    }
}

impl<T: 'static> Pool<T> {
    /// Start the threads. Fails if one cannot have its `T`, or the priority asked for.
    pub fn new(
        name: &str,
        threads: usize,
        priority: Priority,
        tool: impl Fn() -> io::Result<T> + Send + Clone + 'static,
    ) -> io::Result<Pool<T>> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                running: 0,
                waiting: Vec::new(),
                closed: false,
            }),
            work: Condvar::new(),
        });
        // Dropping the pool, as an early return does, stops the threads that did start
        let mut pool = Pool {
            shared,
            threads,
            priority,
        };
        let (started, results) = mpsc::channel();
        for i in 0..threads {
            let (shared, tool, started) = (pool.shared.clone(), tool.clone(), started.clone());
            thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(move || {
                    let ready = priority
                        .apply()
                        .and_then(|()| Ok((tool()?, Priority::current()?)));
                    match ready {
                        Ok((tool, priority)) => {
                            let _ = started.send(Ok(priority));
                            shared.run(tool);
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

    pub fn submit(&self, job: impl FnOnce(&mut T) + Send + 'static) {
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

    pub fn threads(&self) -> usize {
        self.threads
    }

    /// The priority that the threads run with.
    pub fn priority(&self) -> Priority {
        self.priority
    }
}

impl<T> Drop for Pool<T> {
    /// Has the threads stop once the queue is empty. They are not waited for: a job can hold
    /// the last reference to what owns the pool, which is then dropped on one of them.
    fn drop(&mut self) {
        self.shared.queue.lock().closed = true;
        self.shared.work.notify_all();
    }
}

impl<T> Shared<T> {
    fn run(&self, mut tool: T) {
        let mut queue = self.queue.lock();
        loop {
            if let Some(job) = queue.jobs.pop_front() {
                queue.running += 1;
                drop(queue);
                job(&mut tool);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[test]
    fn waits_for_the_queue_to_drain() {
        let pool = Pool::new("test", 4, Priority::default(), || Ok(())).unwrap();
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
        let pool = Pool::new("test", 2, asked, || Ok(())).unwrap();
        assert_eq!(pool.priority(), asked);
        // This thread is left as it was
        assert_ne!(Priority::current().unwrap(), asked);
    }
}
