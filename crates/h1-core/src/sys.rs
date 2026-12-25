//! Operating-system glue: read-only file mapping and a persistent worker pool.

use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

// ---------------------------------------------------------------------------------------------
// File data
// ---------------------------------------------------------------------------------------------

pub enum FileData {
    Mapped { ptr: *const u8, len: usize },
    Owned(Vec<u8>),
}

// SAFETY: the mapping is private and read-only; the pointer is never written through.
unsafe impl Send for FileData {}
unsafe impl Sync for FileData {}

#[cfg(unix)]
mod map {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
    }
    const PROT_READ: i32 = 1;
    const MAP_PRIVATE: i32 = 2;

    pub fn map(file: &std::fs::File, len: usize) -> Option<*const u8> {
        if len == 0 {
            return None;
        }
        // SAFETY: plain read-only private mapping of an open file; failure is reported as MAP_FAILED.
        let p = unsafe { mmap(std::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, file.as_raw_fd(), 0) };
        if p as usize == usize::MAX || p.is_null() { None } else { Some(p as *const u8) }
    }

    pub fn unmap(ptr: *const u8, len: usize) {
        // SAFETY: ptr/len come from a successful mmap and are unmapped exactly once.
        unsafe {
            munmap(ptr as *mut u8, len);
        }
    }
}

impl FileData {
    pub fn open(path: &std::path::Path) -> std::io::Result<FileData> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        #[cfg(unix)]
        {
            if len > 0 && len <= usize::MAX as u64 / 2 {
                if let Some(ptr) = map::map(&file, len as usize) {
                    return Ok(FileData::Mapped { ptr, len: len as usize });
                }
            }
        }
        let mut v = Vec::new();
        use std::io::Read;
        let mut f = file;
        f.read_to_end(&mut v)?;
        Ok(FileData::Owned(v))
    }

    pub fn from_vec(v: Vec<u8>) -> FileData {
        FileData::Owned(v)
    }
}

impl Deref for FileData {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            // SAFETY: the mapping stays valid for the lifetime of self.
            FileData::Mapped { ptr, len } => unsafe { std::slice::from_raw_parts(*ptr, *len) },
            FileData::Owned(v) => v,
        }
    }
}

impl Drop for FileData {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let FileData::Mapped { ptr, len } = self {
            map::unmap(*ptr, *len);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Worker pool
// ---------------------------------------------------------------------------------------------

type JobFn = dyn Fn(usize) + Sync;

struct Job {
    /// Lifetime-erased pointer to the caller's closure; valid while the job is installed.
    f: *const JobFn,
    next: Arc<AtomicUsize>,
    total: usize,
    panicked: Arc<AtomicBool>,
}

// SAFETY: the closure is Sync and outlives the job (see `Pool::run`).
unsafe impl Send for Job {}

struct State {
    job: Option<Job>,
    epoch: u64,
    active: usize,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    idle: Condvar,
}

pub struct Pool {
    shared: Arc<Shared>,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    threads: usize,
    /// Serialises top-level jobs.
    gate: Mutex<()>,
}

thread_local! {
    static IN_POOL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Pool {
    fn new(threads: usize) -> Pool {
        let shared = Arc::new(Shared {
            state: Mutex::new(State { job: None, epoch: 0, active: 0, shutdown: false }),
            wake: Condvar::new(),
            idle: Condvar::new(),
        });
        let mut workers = Vec::new();
        for _ in 1..threads {
            let sh = shared.clone();
            let h = std::thread::Builder::new().stack_size(8 << 20).spawn(move || {
                IN_POOL.with(|c| c.set(true));
                let mut seen = 0u64;
                loop {
                    let (f, next, total, panicked);
                    {
                        let mut st = lock(&sh.state);
                        loop {
                            if st.shutdown {
                                return;
                            }
                            if st.epoch != seen {
                                seen = st.epoch;
                                if let Some(j) = &st.job {
                                    f = j.f;
                                    next = j.next.clone();
                                    total = j.total;
                                    panicked = j.panicked.clone();
                                    st.active += 1;
                                    break;
                                }
                            }
                            st = sh.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // SAFETY: `active` was incremented under the lock while the job was installed, and
                        // `Pool::run` does not return before `active` drops back to zero.
                        let f = unsafe { &*f };
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i >= total {
                                break;
                            }
                            f(i);
                        }
                    }));
                    if r.is_err() {
                        panicked.store(true, Ordering::Relaxed);
                        next.store(usize::MAX / 2, Ordering::Relaxed);
                    }
                    let mut st = lock(&sh.state);
                    st.active -= 1;
                    if st.active == 0 {
                        sh.idle.notify_all();
                    }
                }
            });
            if let Ok(h) = h {
                workers.push(h);
            }
        }
        let threads = workers.len() + 1;
        Pool { shared, workers: Mutex::new(workers), threads, gate: Mutex::new(()) }
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Runs `f(i)` for every `i in 0..total`, distributing indices over the pool. The calling thread
    /// takes part. Calls from inside a worker (or re-entrant calls) run inline.
    pub fn run<F: Fn(usize) + Sync>(&self, total: usize, f: F) {
        if total == 0 {
            return;
        }
        if total == 1 || self.threads == 1 || IN_POOL.with(|c| c.get()) {
            for i in 0..total {
                f(i);
            }
            return;
        }
        let _gate = lock(&self.gate);
        let was = IN_POOL.with(|c| c.replace(true));
        let next = Arc::new(AtomicUsize::new(0));
        let panicked = Arc::new(AtomicBool::new(false));
        {
            let fref: &(dyn Fn(usize) + Sync + '_) = &f;
            // SAFETY: lifetime erasure only; the job is removed and all workers have left it before `f`
            // goes out of scope (the wait below runs even if `f` panics on this thread).
            let fptr: *const JobFn =
                unsafe { std::mem::transmute::<&(dyn Fn(usize) + Sync + '_), &'static JobFn>(fref) };
            let mut st = lock(&self.shared.state);
            st.job = Some(Job { f: fptr, next: next.clone(), total, panicked: panicked.clone() });
            st.epoch += 1;
            drop(st);
            self.shared.wake.notify_all();
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= total {
                    break;
                }
                f(i);
            }
        }));
        if r.is_err() {
            next.store(usize::MAX / 2, Ordering::Relaxed);
        }
        {
            let mut st = lock(&self.shared.state);
            st.job = None;
            while st.active != 0 {
                st = self.shared.idle.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
        IN_POOL.with(|c| c.set(was));
        drop(_gate);
        if let Err(p) = r {
            std::panic::resume_unwind(p);
        }
        if panicked.load(Ordering::Relaxed) {
            panic!("worker thread panicked");
        }
    }

    /// Stops and joins the workers. The pool keeps working afterwards, inline.
    pub fn shutdown(&self) {
        {
            let mut st = lock(&self.shared.state);
            st.shutdown = true;
        }
        self.shared.wake.notify_all();
        let hs: Vec<_> = lock(&self.workers).drain(..).collect();
        for h in hs {
            let _ = h.join();
        }
    }
}

static POOL: OnceLock<Pool> = OnceLock::new();
static THREADS_OVERRIDE: AtomicUsize = AtomicUsize::new(0);

/// Sets the number of threads of the global pool. Only effective before its first use.
pub fn set_threads(n: usize) {
    THREADS_OVERRIDE.store(n, Ordering::Relaxed);
}

pub fn pool() -> &'static Pool {
    POOL.get_or_init(|| {
        let mut n = THREADS_OVERRIDE.load(Ordering::Relaxed);
        #[cfg(feature = "prof")]
        if let Some(v) = std::env::var("H1_THREADS").ok().and_then(|v| v.parse().ok()) {
            n = v;
        }
        if n == 0 {
            n = std::thread::available_parallelism().map(|v| v.get()).unwrap_or(1);
        }
        Pool::new(n.clamp(1, 64))
    })
}

/// Lets go of `x` without the caller waiting for it: giving much memory back to the system takes long,
/// and nobody needs it done to go on.
pub fn drop_aside<T: Send + 'static>(x: T) {
    // With no thread to be had it is dropped here, as it would have been.
    let _ = std::thread::Builder::new().spawn(move || drop(x));
}

/// How many threads to give to work whose results are taken in order. There a thread on a core slower
/// than the others holds all of them back while they wait for it, which costs more than the core gives:
/// where the system tells its fast cores from its slow ones, no more threads than fast cores.
pub fn abreast() -> usize {
    let n = pool().threads();
    #[cfg(target_os = "macos")]
    if THREADS_OVERRIDE.load(Ordering::Relaxed) == 0
        && let Some(fast) = fast_cores()
    {
        return n.min(fast);
    }
    n
}

/// The cores of the fastest kind, on a machine that has more than one kind and says so.
#[cfg(target_os = "macos")]
fn fast_cores() -> Option<usize> {
    unsafe extern "C" {
        fn sysctlbyname(name: *const std::ffi::c_char, old: *mut std::ffi::c_void, old_len: *mut usize, new: *mut std::ffi::c_void, new_len: usize) -> i32;
    }
    let mut n = 0i32;
    let mut len = size_of::<i32>();
    // SAFETY: the name ends in a zero, and the value is written in the `len` bytes of `n` at most.
    let r = unsafe { sysctlbyname(c"hw.perflevel0.logicalcpu".as_ptr(), (&raw mut n).cast(), &mut len, std::ptr::null_mut(), 0) };
    (r == 0 && len == size_of::<i32>() && n > 0).then_some(n as usize)
}

/// Shuts the global pool down if it was ever started.
pub fn shutdown_pool() {
    if let Some(p) = POOL.get() {
        p.shutdown();
    }
}

/// A `Sync` cell for handing disjoint mutable chunks to pool tasks.
pub struct SharedMut<T: ?Sized>(std::cell::UnsafeCell<*mut T>);
unsafe impl<T: ?Sized + Send> Sync for SharedMut<T> {}
impl<T: ?Sized> SharedMut<T> {
    pub fn new(r: &mut T) -> Self {
        SharedMut(std::cell::UnsafeCell::new(r as *mut T))
    }
    /// # Safety
    /// Callers must touch disjoint parts of the target from different threads, and the target must
    /// outlive every use.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get(&self) -> &mut T {
        unsafe { &mut **self.0.get() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_runs_everything_once() {
        let p = Pool::new(4);
        for round in 0..50 {
            let n = 1 + round * 37;
            let hits: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
            p.run(n, |i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
        }
        // Nested use runs inline.
        let total = AtomicUsize::new(0);
        p.run(8, |_| {
            p.run(8, |_| {
                total.fetch_add(1, Ordering::Relaxed);
            });
        });
        assert_eq!(total.load(Ordering::Relaxed), 64);
        p.shutdown();
        let total = AtomicUsize::new(0);
        p.run(8, |_| {
            total.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(total.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn pool_propagates_panics() {
        let p = Pool::new(3);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            p.run(100, |i| {
                if i == 57 {
                    panic!("boom");
                }
            });
        }));
        assert!(r.is_err());
        let total = AtomicUsize::new(0);
        p.run(10, |_| {
            total.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(total.load(Ordering::Relaxed), 10);
        p.shutdown();
    }
}
