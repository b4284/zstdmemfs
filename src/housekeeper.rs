//! What is done without being asked for: removing files that are no longer used, and giving
//! memory back to the system.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use fuser::{INodeNo, Notifier};
use parking_lot::{Condvar, Mutex, RwLock};

use crate::daemon::log;
use crate::store::Store;
use crate::tree::{Idle, Removed, Tree};

/// Which files to remove, where they have no ttl of their own. By default, none. One that is open
/// never is.
#[derive(Clone, Copy, Debug, Default)]
pub struct Policy {
    /// Those not used for this long
    pub ttl: Option<Duration>,
    /// Once more memory than this is used, those not used for longest, until it no longer is.
    /// The one closed last stays even so, unless its place is needed for another
    pub retention: Option<u64>,
}

pub struct Housekeeper {
    tree: Arc<RwLock<Tree>>,
    store: Arc<Store>,
    pub policy: Policy,
    chores: Mutex<Chores>,
    wake: Condvar,
    pub removed_files: AtomicU64,
    pub removed_bytes: AtomicU64,
}

#[derive(Default)]
struct Chores {
    wanted: bool,
    /// Names that are gone and that the kernel has yet to be told of
    removed: Vec<Removed>,
}

/// How long to rest between rounds, as each goes through all files
const REST: Duration = Duration::from_millis(100);
/// How often to give memory back at most, as what is written next has to ask for it again
const GIVE_BACK_EVERY: Duration = Duration::from_secs(1);

impl Housekeeper {
    pub fn new(tree: Arc<RwLock<Tree>>, store: Arc<Store>, policy: Policy) -> Housekeeper {
        Housekeeper {
            tree,
            store,
            policy,
            chores: Mutex::default(),
            wake: Condvar::new(),
            removed_files: AtomicU64::new(0),
            removed_bytes: AtomicU64::new(0),
        }
    }

    /// To be called after what can leave something to do. Does none of it itself.
    pub fn check(&self) {
        let retention = self.policy.retention;
        if retention.is_some_and(|retention| self.store.used() > retention)
            || self.store.has_much_to_give_back()
        {
            self.look();
        }
    }

    /// Have the files looked at, for there may be one that is due earlier than was known.
    pub fn look(&self) {
        self.chores.lock().wanted = true;
        self.wake.notify_one();
    }

    /// Whether there is room for `bytes` more, after removing files for it if they may be.
    pub fn make_room(&self, bytes: usize) -> bool {
        if !self.store.has_room(bytes) && self.policy.retention.is_some() {
            self.remove_unused(bytes as u64);
        }
        self.store.has_room(bytes)
    }

    /// Do what there is to do, whenever there is, for good.
    ///
    /// The kernel is told of removed names from here alone. It locks the directory for that,
    /// which it also does while it waits for an answer to a request.
    pub fn run(&self, notifier: &Notifier) {
        let mut gave_back = Instant::now();
        loop {
            let due = self.remove_unused(0);
            let removed = std::mem::take(&mut self.chores.lock().removed);
            for name in removed {
                log(format_args!(
                    "removed {}: no longer used",
                    name.path.display()
                ));
                // Fails if the kernel does not know the name, in which case it need not
                let (parent, ino) = (INodeNo(name.parent), INodeNo(name.ino));
                let _ = notifier.delete(parent, ino, &name.name);
            }
            if self.store.has_much_to_give_back() && gave_back.elapsed() >= GIVE_BACK_EVERY {
                self.store.give_back();
                gave_back = Instant::now();
            }
            thread::sleep(REST);
            let mut chores = self.chores.lock();
            let done = chores.removed.is_empty() && !self.store.has_much_to_give_back();
            if done && !chores.wanted {
                match due {
                    Some(due) => drop(self.wake.wait_for(&mut chores, due)),
                    None => self.wake.wait(&mut chores),
                }
            }
            chores.wanted = false;
        }
    }

    /// Remove the files that the policy no longer keeps, and if it has a retention, more for
    /// `room` bytes to be free. Returns when to look again.
    fn remove_unused(&self, room: u64) -> Option<Duration> {
        let Policy { ttl, retention } = self.policy;
        let (now, idle) = {
            let tree = self.tree.read();
            if ttl.is_none() && retention.is_none() && !tree.has_ttls() {
                return None;
            }
            (tree.now(), tree.idle())
        };
        let expiry = |file: &Idle| Some(file.used_at + file.ttl.or(ttl)?);
        let (mut unused, mut idle): (Vec<_>, Vec<_>) = idle
            .into_iter()
            .partition(|file| expiry(file).is_some_and(|expiry| expiry <= now));
        let next = idle.iter().filter_map(expiry).min();
        // What is in use now is due no earlier than after a whole `ttl`. If it has one of its
        // own, that is looked at once it is closed
        let due = next.map(|expiry| expiry - now).into_iter().chain(ttl).min();
        if let Some(retention) = retention {
            let most = retention.min(self.store.limit().saturating_sub(room));
            let expired: u64 = unused.iter().map(|file| file.allocated).sum();
            let mut used = self.store.used().saturating_sub(expired);
            // Were the last one to go as well, a file too large to keep would be gone as soon
            // as it is written. That is unless another cannot be written otherwise
            let spared = usize::from(room == 0);
            let mut count = 0;
            while used > most && count + spared < idle.len() {
                used = used.saturating_sub(idle[count].allocated);
                count += 1;
            }
            unused.extend(idle.drain(..count));
        }
        if !unused.is_empty() {
            let (removed, contents) = self.tree.write().remove_idle(&unused);
            self.removed_files.fetch_add(contents.len() as u64, Relaxed);
            let before = self.store.used();
            drop(contents);
            let freed = before.saturating_sub(self.store.used());
            self.removed_bytes.fetch_add(freed, Relaxed);
            let mut chores = self.chores.lock();
            chores.removed.extend(removed);
            self.wake.notify_one();
        }
        due
    }
}
