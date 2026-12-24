//! Work the connections share. What is asked for is made once, by one of a few threads with tools
//! of their own, however many ask for it, and is kept while there is room.

use std::collections::HashMap;
use std::hash::Hash;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How often somebody who waits looks whether it is still worth it.
const LOOK: Duration = Duration::from_millis(30);
/// How long a failure is remembered before trying again.
const SULK: Duration = Duration::from_secs(20);

pub trait Key: Clone + Eq + Hash {
    /// Keys whose work is likely to be slow together: they may not take every thread.
    fn group(&self) -> u64;
}

impl Key for u32 {
    fn group(&self) -> u64 {
        u64::from(*self)
    }
}

/// How soon something is needed. Threads take what is urgent first and leave one of them free of
/// what can wait.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Rush {
    /// In sight.
    Now,
    /// About to be.
    Soon,
    /// Thumbnails and pages read ahead.
    Later,
}

pub enum Answer<V> {
    Ready(Arc<V>),
    Failed(String),
    /// Whoever asked is no longer there, or the desk has closed.
    Gone,
}

type Made<V> = Result<Arc<V>, String>;

struct Job<K, V> {
    key: K,
    rush: Rush,
    turn: u64,
    askers: usize,
    made: Arc<OnceLock<Made<V>>>,
    running: bool,
}

struct Kept<V> {
    made: Made<V>,
    bytes: usize,
    used: u64,
    since: Instant,
}

struct State<K, V> {
    jobs: Vec<Job<K, V>>,
    kept: HashMap<K, Kept<V>>,
    bytes: usize,
    turn: u64,
    threads: usize,
    closed: bool,
}

pub struct Desk<K, V> {
    state: Mutex<State<K, V>>,
    work: Condvar,
    done: Condvar,
    /// Bytes of finished work to keep.
    room: usize,
}

impl<K: Key, V> Desk<K, V> {
    pub fn new(room: usize) -> Desk<K, V> {
        let state = State { jobs: Vec::new(), kept: HashMap::new(), bytes: 0, turn: 0, threads: 0, closed: false };
        Desk { state: Mutex::new(state), work: Condvar::new(), done: Condvar::new(), room }
    }

    fn lock(&self) -> MutexGuard<'_, State<K, V>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for `key` until it is made or `gone` says that nobody wants it any more; work not yet
    /// begun is then dropped.
    pub fn get(&self, key: &K, rush: Rush, mut gone: impl FnMut() -> bool) -> Answer<V> {
        let mut st = self.lock();
        if st.closed {
            return Answer::Gone;
        }
        if let Some(made) = st.kept(key) {
            return answer(made);
        }
        let made = st.ask(key, rush, 1);
        self.work.notify_all();
        loop {
            if let Some(made) = made.get() {
                return answer(made.clone());
            }
            if st.closed {
                return Answer::Gone;
            }
            let (back, wait) = self.done.wait_timeout(st, LOOK).unwrap_or_else(|e| e.into_inner());
            st = back;
            if !wait.timed_out() {
                continue;
            }
            drop(st);
            let gone = gone();
            st = self.lock();
            if gone && made.get().is_none() {
                if let Some(i) = st.jobs.iter().position(|j| j.key == *key) {
                    st.jobs[i].askers -= 1;
                    if st.jobs[i].askers == 0 && !st.jobs[i].running {
                        st.jobs.swap_remove(i);
                    }
                }
                return Answer::Gone;
            }
        }
    }

    /// Asks for something nobody is waiting for yet.
    pub fn ahead(&self, key: &K) {
        let mut st = self.lock();
        if !st.closed && st.kept(key).is_none() && !st.jobs.iter().any(|j| j.key == *key) {
            st.ask(key, Rush::Later, 1);
            self.work.notify_all();
        }
    }

    /// Does the work of the desk until it closes: `make` gives each thing and its size in bytes.
    /// When it panics the tool may be in any state, and `mend` has to make it good again.
    pub fn serve<T>(
        &self,
        mut tool: T,
        make: impl Fn(&mut T, &K) -> Result<(V, usize), String>,
        mend: impl Fn(&mut T),
    ) {
        self.lock().threads += 1;
        loop {
            let (key, made) = {
                let mut st = self.lock();
                loop {
                    if st.closed {
                        return;
                    }
                    if let Some(i) = st.pick() {
                        st.jobs[i].running = true;
                        break (st.jobs[i].key.clone(), st.jobs[i].made.clone());
                    }
                    st = self.work.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };
            let out = catch_unwind(AssertUnwindSafe(|| make(&mut tool, &key)));
            let (out, bytes) = match out {
                Ok(Ok((v, bytes))) => (Ok(Arc::new(v)), bytes),
                Ok(Err(e)) => (Err(e), 0),
                Err(_) => {
                    mend(&mut tool);
                    (Err("error interno".to_string()), 0)
                }
            };
            let mut st = self.lock();
            st.jobs.retain(|j| j.key != key);
            st.keep(key, out.clone(), bytes, self.room);
            let _ = made.set(out);
            drop(st);
            self.done.notify_all();
            // Something may have been held back because of this job.
            self.work.notify_all();
        }
    }

    pub fn close(&self) {
        self.lock().closed = true;
        self.work.notify_all();
        self.done.notify_all();
    }
}

fn answer<V>(made: Made<V>) -> Answer<V> {
    match made {
        Ok(v) => Answer::Ready(v),
        Err(e) => Answer::Failed(e),
    }
}

impl<K: Key, V> State<K, V> {
    fn kept(&mut self, key: &K) -> Option<Made<V>> {
        self.turn += 1;
        let k = self.kept.get_mut(key)?;
        if k.made.is_err() && k.since.elapsed() > SULK {
            self.kept.remove(key);
            return None;
        }
        k.used = self.turn;
        Some(k.made.clone())
    }

    fn ask(&mut self, key: &K, rush: Rush, askers: usize) -> Arc<OnceLock<Made<V>>> {
        self.turn += 1;
        if let Some(j) = self.jobs.iter_mut().find(|j| j.key == *key) {
            j.askers += askers;
            j.rush = j.rush.min(rush);
            return j.made.clone();
        }
        let made = Arc::new(OnceLock::new());
        self.jobs.push(Job { key: key.clone(), rush, turn: self.turn, askers, made: made.clone(), running: false });
        made
    }

    /// The job to do next, if any may start.
    fn pick(&self) -> Option<usize> {
        let most = (self.threads.saturating_sub(1)).max(1);
        let busy = |f: &dyn Fn(&Job<K, V>) -> bool| self.jobs.iter().filter(|j| j.running && f(j)).count();
        let idle = busy(&|j| j.rush == Rush::Later) < most;
        let jobs = self.jobs.iter().enumerate().filter(|(_, j)| {
            let group = j.key.group();
            !j.running && (j.rush < Rush::Later || idle) && busy(&|o| o.key.group() == group) < most
        });
        jobs.min_by_key(|(_, j)| (j.rush, j.turn)).map(|(i, _)| i)
    }

    /// Puts something away and throws out what has gone unused the longest if there is no room.
    fn keep(&mut self, key: K, made: Made<V>, bytes: usize, room: usize) {
        self.turn += 1;
        self.bytes += bytes;
        let kept = Kept { made, bytes, used: self.turn, since: Instant::now() };
        if let Some(old) = self.kept.insert(key, kept) {
            self.bytes -= old.bytes;
        }
        if self.bytes <= room && self.kept.len() < 1 << 14 {
            return;
        }
        // Down to a bit less, not to go over everything again next time.
        let mut all: Vec<(u64, K)> = self.kept.iter().map(|(k, v)| (v.used, k.clone())).collect();
        all.sort_unstable_by_key(|a| a.0);
        // The last one is what has just been made.
        all.pop();
        for (_, k) in all {
            if self.bytes <= room - room / 8 && self.kept.len() < 1 << 13 {
                break;
            }
            if let Some(old) = self.kept.remove(&k) {
                self.bytes -= old.bytes;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    fn ready(a: Answer<u32>) -> u32 {
        match a {
            Answer::Ready(v) => *v,
            Answer::Failed(e) => panic!("{e}"),
            Answer::Gone => panic!("gone"),
        }
    }

    #[test]
    fn everything_is_made_once() {
        let desk = Desk::<u32, u32>::new(1 << 20);
        let made = AtomicUsize::new(0);
        thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    desk.serve((), |_, k| {
                        made.fetch_add(1, Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(2));
                        Ok((k * 2, 1))
                    }, |_| {})
                });
            }
            let askers: Vec<_> = (0..8)
                .map(|_| s.spawn(|| for k in 0..20 { assert_eq!(ready(desk.get(&k, Rush::Now, || false)), 2 * k) }))
                .collect();
            askers.into_iter().for_each(|a| a.join().unwrap());
            desk.close();
        });
        assert_eq!(made.load(Ordering::Relaxed), 20);
        assert!(matches!(desk.get(&1, Rush::Now, || false), Answer::Gone));
    }

    #[test]
    fn room_is_bounded_and_the_oldest_leave() {
        let desk = Desk::<u32, u32>::new(100);
        thread::scope(|s| {
            s.spawn(|| desk.serve((), |_, k| Ok((*k, 30)), |_| {}));
            for k in [1, 2, 3, 1, 4] {
                ready(desk.get(&k, Rush::Now, || false));
            }
            let mut left: Vec<u32> = desk.lock().kept.keys().copied().collect();
            left.sort_unstable();
            assert_eq!((left, desk.lock().bytes), (vec![1, 4], 60));
            desk.close();
        });
    }

    #[test]
    fn failures_and_panics_leave_the_thread_working() {
        let desk = Desk::<u32, u32>::new(100);
        let mended = AtomicUsize::new(0);
        thread::scope(|s| {
            s.spawn(|| {
                let make = |_: &mut (), k: &u32| match k {
                    0 => Err("malo".to_string()),
                    1 => panic!("probando"),
                    _ => Ok((*k, 1)),
                };
                desk.serve((), make, |_| {
                    mended.fetch_add(1, Ordering::Relaxed);
                })
            });
            assert!(matches!(desk.get(&0, Rush::Now, || false), Answer::Failed(e) if e == "malo"));
            assert!(matches!(desk.get(&1, Rush::Now, || false), Answer::Failed(_)));
            assert_eq!(ready(desk.get(&2, Rush::Now, || false)), 2);
            desk.close();
        });
        assert_eq!(mended.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn order_and_cancelling() {
        let desk = Desk::<u32, u32>::new(1 << 20);
        let order = Mutex::new(Vec::new());
        let hold = Mutex::new(());
        let first = hold.lock().unwrap();
        thread::scope(|s| {
            s.spawn(|| {
                desk.serve((), |_, k| {
                    order.lock().unwrap().push(*k);
                    drop(hold.lock());
                    Ok((*k, 1))
                }, |_| {})
            });
            s.spawn(|| ready(desk.get(&1, Rush::Now, || false)));
            while order.lock().unwrap().is_empty() {
                thread::yield_now();
            }
            // Behind the first one, which is taking its time.
            desk.ahead(&2);
            assert!(matches!(desk.get(&3, Rush::Now, || true), Answer::Gone));
            s.spawn(|| ready(desk.get(&4, Rush::Now, || false)));
            while desk.lock().jobs.len() < 3 {
                thread::yield_now();
            }
            drop(first);
            assert_eq!(ready(desk.get(&2, Rush::Later, || false)), 2);
            desk.close();
        });
        assert_eq!(*order.lock().unwrap(), [1, 4, 2]);
    }

    #[test]
    fn slow_groups_and_idle_work_leave_a_thread_free() {
        #[derive(Clone, PartialEq, Eq, Hash)]
        struct K(u32, u32);
        impl Key for K {
            fn group(&self) -> u64 {
                u64::from(self.0)
            }
        }
        let desk = Desk::<K, u32>::new(1 << 20);
        let hold = Mutex::new(());
        let slow = hold.lock().unwrap();
        thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    desk.serve((), |_, k: &K| {
                        if k.0 != 9 {
                            drop(hold.lock());
                        }
                        Ok((k.1, 1))
                    }, |_| {})
                });
            }
            while desk.lock().threads < 3 {
                thread::yield_now();
            }
            for i in 0..5 {
                desk.ahead(&K(0, i));
            }
            // Thumbnails or not, one page or many: something else still gets through.
            assert_eq!(ready(desk.get(&K(9, 7), Rush::Now, || false)), 7);
            drop(slow);
            desk.close();
        });
    }
}
