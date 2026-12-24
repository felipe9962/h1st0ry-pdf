//! [`Program::eval_many`]: chooses how to evaluate a set of points.

use std::cell::RefCell;
use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::Program;
use crate::exec::{self, Scratch};
use crate::ir::Assume;
use crate::kern::Machine;
use crate::plan::Plan;

/// What the plans take for granted, from the fastest code to the most
/// general. The points that break an assumption are evaluated again with the
/// next plan, and those that no plan can follow, by the interpreter.
pub(crate) const TIERS: [Assume; 4] = [
    Assume { positive: true, fits: true, tame: true },
    Assume { positive: false, fits: true, tame: true },
    Assume { positive: false, fits: true, tame: false },
    Assume { positive: false, fits: false, tame: false },
];
/// Points that pay for the compilation of a plan.
const WORTH: usize = 48;

/// Plans of a program, compiled when first needed.
#[derive(Default)]
pub struct Engine {
    plans: [OnceLock<Option<Plan>>; TIERS.len()],
    /// Tier to begin with: raised when the points at hand keep failing. It
    /// only affects speed.
    tier: AtomicUsize,
    /// Points evaluated so far by the interpreter.
    seen: AtomicUsize,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Engine")
    }
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::default();
}

impl Program {
    /// Evaluates `inputs.len() / n_in` points: `inputs` holds the
    /// coordinates of one point after another, `out` receives `n_out` values
    /// per point. The results are those of [`Program::eval`] on each point,
    /// bit for bit. Returns false if any point failed; the output of those
    /// is zero.
    ///
    /// The program is analysed and compiled the first time that enough
    /// points are asked for. Points are processed in groups of a few hundred
    /// up to many thousands, so it pays to pass many rows at a time. Threads
    /// can share a program and work on different points.
    pub fn eval_many(&self, inputs: &[f64], out: &mut [f64]) -> bool {
        let (i, o) = (self.n_in, self.n_out);
        if i == 0 || o == 0 {
            // Nothing varies, or nothing comes out.
            return match o {
                0 => inputs.chunks_exact(i.max(1)).all(|x| self.eval(x, &mut [])),
                _ => {
                    let mut v = vec![0.0; o];
                    let ok = self.eval(&[], &mut v);
                    out.chunks_exact_mut(o).for_each(|p| p.copy_from_slice(&v));
                    ok
                }
            };
        }
        let n = (inputs.len() / i).min(out.len() / o);
        let (inputs, out) = (&inputs[..n * i], &mut out[..n * o]);
        let e = &self.batch;
        if n < WORTH && e.seen.fetch_add(n, Relaxed) < WORTH {
            return self.each(inputs, out);
        }
        SCRATCH.with(|s| match s.try_borrow_mut() {
            Ok(mut s) => self.tiers(e.tier.load(Relaxed), n, Machine::best(), inputs, out, &mut s),
            Err(_) => self.each(inputs, out),
        })
    }

    /// Analyses and compiles the program now rather than on first use.
    /// Never needed; it saves the first group of threads some waiting.
    pub fn prepare(&self) {
        if self.n_in > 0 && self.n_out > 0 {
            self.plan(0, Machine::best());
        }
    }

    /// One line about how [`Program::eval_many`] deals with the program, for
    /// tools and tests.
    #[doc(hidden)]
    pub fn describe(&self) -> String {
        self.plan(self.batch.tier.load(Relaxed), Machine::best()).map_or("interpreter".into(), Plan::summary)
    }

    /// One point after another, with the interpreter.
    pub(crate) fn each(&self, inputs: &[f64], out: &mut [f64]) -> bool {
        let points = inputs.chunks_exact(self.n_in).zip(out.chunks_exact_mut(self.n_out));
        points.fold(true, |ok, (x, y)| self.eval(x, y) & ok)
    }

    /// The plan of a tier.
    fn plan(&self, tier: usize, m: Machine) -> Option<&Plan> {
        self.batch.plans.get(tier)?.get_or_init(|| Plan::build(&self.code, self.n_in, self.n_out, TIERS[tier], m)).as_ref()
    }

    /// Evaluates the points with the plan of a tier, then those it could not
    /// follow with the next one. `all` counts the points of the whole call.
    pub(crate) fn tiers(&self, tier: usize, all: usize, m: Machine, inputs: &[f64], out: &mut [f64], s: &mut Scratch) -> bool {
        let Some(p) = self.plan(tier, m) else {
            return self.each(inputs, out);
        };
        let (i, o) = (self.n_in, self.n_out);
        let mut bad = Vec::new();
        exec::run(p, m, i, o, inputs, out, s, |id| bad.push(id));
        // Worth starting here when many points needed it. Those that fail
        // everywhere say nothing about the tiers.
        let good = inputs.len() / i - bad.len();
        if all >= 256 && good * 8 > all {
            self.batch.tier.fetch_max(tier, Relaxed);
        }
        if bad.len() < WORTH || tier + 1 >= TIERS.len() {
            return bad.iter().fold(true, |ok, &p| self.eval(&inputs[p * i..][..i], &mut out[p * o..][..o]) & ok);
        }
        let xs: Vec<f64> = bad.iter().flat_map(|&p| &inputs[p * i..][..i]).copied().collect();
        let mut ys = vec![0.0; bad.len() * o];
        let ok = self.tiers(tier + 1, all, m, &xs, &mut ys, s);
        for (&p, y) in bad.iter().zip(ys.chunks_exact(o)) {
            out[p * o..][..o].copy_from_slice(y);
        }
        ok
    }
}
