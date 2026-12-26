//! Scope timers, to find where the time goes: `let _p = h1_core::prof!("name");` adds the time until
//! the end of the scope to the slot of that line. With the `prof` feature off it all compiles to nothing.
//! Times of scopes that run in several threads add up; nested scopes count in both. Beside the time
//! that went by is the processor time of the thread the scope ran on, which a busy machine does not
//! stretch and which leaves out the waits for other threads.

#[cfg(feature = "prof")]
mod on {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    pub struct Slot {
        name: &'static str,
        ns: AtomicU64,
        cpu: AtomicU64,
        calls: AtomicU64,
        listed: AtomicBool,
    }

    static SLOTS: Mutex<Vec<&'static Slot>> = Mutex::new(Vec::new());

    /// With `H1_TRACE=FILE` in the environment, the scopes that took this long, in nanoseconds, are written
    /// to FILE at the end: thread, name, and the microseconds they began and ended at.
    const LONG: u64 = 20_000;
    static BEGAN: OnceLock<Option<Instant>> = OnceLock::new();
    static EVENTS: Mutex<Vec<(String, &'static str, u64, u64)>> = Mutex::new(Vec::new());

    pub fn start() {
        BEGAN.get_or_init(|| std::env::var_os("H1_TRACE").map(|_| Instant::now()));
    }

    fn trace() {
        let Some(file) = std::env::var_os("H1_TRACE") else { return };
        let Ok(v) = EVENTS.lock() else { return };
        let rows: String = v.iter().map(|(t, n, a, b)| format!("{t} {n} {a} {b}\n")).collect();
        let _ = std::fs::write(file, rows);
    }

    pub struct Scope(&'static Slot, Instant, u64);

    /// Processor time of this thread, in nanoseconds.
    #[cfg(target_os = "linux")]
    fn cpu_ns() -> u64 {
        const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
        unsafe extern "C" {
            fn clock_gettime(clock: i32, time: *mut [i64; 2]) -> i32;
        }
        let mut t = [0i64; 2];
        // SAFETY: a plain call into the C library with a place for the two numbers it writes.
        unsafe {
            clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut t);
        }
        t[0] as u64 * 1_000_000_000 + t[1] as u64
    }

    #[cfg(not(target_os = "linux"))]
    fn cpu_ns() -> u64 {
        0
    }

    impl Slot {
        pub const fn new(name: &'static str) -> Slot {
            Slot { name, ns: AtomicU64::new(0), cpu: AtomicU64::new(0), calls: AtomicU64::new(0), listed: AtomicBool::new(false) }
        }

        #[inline]
        pub fn enter(&'static self) -> Scope {
            if !self.listed.swap(true, Ordering::Relaxed) {
                if let Ok(mut v) = SLOTS.lock() {
                    v.push(self);
                }
            }
            Scope(self, Instant::now(), cpu_ns())
        }
    }

    impl Drop for Scope {
        #[inline]
        fn drop(&mut self) {
            let ns = self.1.elapsed().as_nanos() as u64;
            self.0.ns.fetch_add(ns, Ordering::Relaxed);
            self.0.cpu.fetch_add(cpu_ns().saturating_sub(self.2), Ordering::Relaxed);
            self.0.calls.fetch_add(1, Ordering::Relaxed);
            if ns >= LONG
                && let Some(Some(began)) = BEGAN.get()
                && let Ok(mut v) = EVENTS.lock()
            {
                let at = self.1.duration_since(*began).as_nanos() as u64;
                v.push((format!("{:?}", std::thread::current().id()), self.0.name, at / 1000, (at + ns) / 1000));
            }
        }
    }

    /// Writes the table to stderr, slowest first.
    pub fn report() {
        super::sampler::report();
        trace();
        let Ok(v) = SLOTS.lock() else { return };
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let mut rows: Vec<(u64, u64, u64, &str)> = v.iter().map(|s| (load(&s.ns), load(&s.cpu), load(&s.calls), s.name)).collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0));
        for (ns, cpu, calls, name) in rows {
            eprintln!("prof {:>10.3} ms {:>10.3} cpu {:>10} x  {}", ns as f64 / 1e6, cpu as f64 / 1e6, calls, name);
        }
    }
}

/// A sampling profiler for the same builds: with `H1_SAMPLES=FILE` in the environment, where the
/// program was each millisecond of processor time is written to FILE at the end, as offsets into the
/// executable (`addr2line` names them).
#[cfg(all(feature = "prof", target_os = "linux", target_arch = "x86_64"))]
mod sampler {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MOST: usize = 1 << 18;
    /// Places written with each sample: where the program was, and what may be its callers.
    const DEEP: usize = 8;
    static PCS: [[AtomicUsize; DEEP]; MOST] = [const { [const { AtomicUsize::new(0) }; DEEP] }; MOST];
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    /// Where the program itself is in memory.
    static TEXT: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

    const SIGPROF: i32 = 27;
    const ITIMER_PROF: i32 = 2;
    const SA_SIGINFO: i32 = 4;
    const SA_RESTART: i32 = 0x1000_0000;
    /// Where the instruction pointer is in the context a handler gets.
    const RIP: usize = 40 + 16 * 8;
    const RSP: usize = 40 + 15 * 8;

    #[repr(C)]
    struct Action {
        handler: usize,
        mask: [u64; 16],
        flags: i32,
        restorer: usize,
    }

    unsafe extern "C" {
        fn sigaction(sig: i32, new: *const Action, old: *mut Action) -> i32;
        fn setitimer(which: i32, new: *const [i64; 4], old: *mut [i64; 4]) -> i32;
    }

    extern "C" fn tick(_sig: i32, _info: *const u8, context: *const u8) {
        let i = SEEN.fetch_add(1, Ordering::Relaxed);
        if i < MOST {
            // SAFETY: the kernel hands a context of this layout to a handler set with SA_SIGINFO.
            let (pc, sp) = unsafe { (context.add(RIP).cast::<usize>().read(), context.add(RSP).cast::<usize>().read()) };
            PCS[i][0].store(pc, Ordering::Relaxed);
            // What looks like a place in the program among the first things on the stack: the
            // callers, most likely, with now and then one left over from an earlier call.
            let (from, to) = (TEXT[0].load(Ordering::Relaxed), TEXT[1].load(Ordering::Relaxed));
            let mut slots = PCS[i][1..].iter();
            for k in 0..160 {
                // SAFETY: the stack of the thread the signal found running goes on well past its
                // pointer, down in `main` or in the function a thread starts in.
                let v = unsafe { (sp as *const usize).add(k).read() };
                if v >= from && v < to {
                    match slots.next() {
                        Some(slot) => slot.store(v, Ordering::Relaxed),
                        None => break,
                    }
                }
            }
        }
    }

    pub fn start() {
        if std::env::var_os("H1_SAMPLES").is_none() {
            return;
        }
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let own = maps.lines().next().and_then(|l| l.split_whitespace().nth(5)).unwrap_or("").to_string();
        let ends = |l: &str| {
            let (a, b) = l.split_whitespace().next()?.split_once('-')?;
            Some((usize::from_str_radix(a, 16).ok()?, usize::from_str_radix(b, 16).ok()?))
        };
        for l in maps.lines().filter(|l| l.contains(" r-xp ") && l.ends_with(&own)) {
            if let Some((a, b)) = ends(l) {
                TEXT[0].store(a, Ordering::Relaxed);
                TEXT[1].store(b, Ordering::Relaxed);
            }
        }
        let action = Action { handler: tick as *const () as usize, mask: [0; 16], flags: SA_SIGINFO | SA_RESTART, restorer: 0 };
        let every = [0i64, 1000, 0, 1000];
        // SAFETY: plain calls into the C library with arguments of the layout it expects.
        unsafe {
            sigaction(SIGPROF, &action, std::ptr::null_mut());
            setitimer(ITIMER_PROF, &every, std::ptr::null_mut());
        }
    }

    pub fn report() {
        let Some(file) = std::env::var_os("H1_SAMPLES") else { return };
        let off = [0i64; 4];
        // SAFETY: as above.
        unsafe {
            setitimer(ITIMER_PROF, &off, std::ptr::null_mut());
        }
        // The executable is the first thing mapped. The whole map goes beside the samples, for
        // those that fall in a library.
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let base = usize::from_str_radix(maps.split('-').next().unwrap_or(""), 16).unwrap_or(0);
        let mut beside = file.clone();
        beside.push(".maps");
        let _ = std::fs::write(beside, &maps);
        let n = SEEN.load(Ordering::Relaxed).min(MOST);
        let mut out = String::with_capacity(n * 10);
        for pcs in &PCS[..n] {
            for pc in pcs {
                let pc = pc.load(Ordering::Relaxed);
                if pc != 0 {
                    out.push_str(&format!("{:x} ", pc.wrapping_sub(base)));
                }
            }
            out.push('\n');
        }
        let _ = std::fs::write(file, out);
    }
}

#[cfg(not(all(feature = "prof", target_os = "linux", target_arch = "x86_64")))]
mod sampler {
    pub fn start() {}
    #[cfg(feature = "prof")]
    pub fn report() {}
}

/// Starts whatever measures the whole run.
pub fn start() {
    on::start();
    sampler::start();
}

#[cfg(not(feature = "prof"))]
mod on {
    pub struct Slot;
    pub struct Scope;

    impl Slot {
        pub const fn new(_name: &'static str) -> Slot {
            Slot
        }

        #[inline(always)]
        pub fn enter(&'static self) -> Scope {
            Scope
        }
    }

    pub fn start() {}
    pub fn report() {}
}

pub use on::{Scope, Slot, report};

#[macro_export]
macro_rules! prof {
    ($name:literal) => {{
        static SLOT: $crate::prof::Slot = $crate::prof::Slot::new($name);
        SLOT.enter()
    }};
}
