//! Bounds on the memory and work that file data can ask for.

use crate::error::Error;

/// Work allowed however small the file is.
const BASE_STEPS: u64 = 1 << 20;
/// Work allowed for each byte of packet data. A packet takes at least one byte and visits its
/// code-blocks only as far as its header has bits for them.
const STEPS_PER_BYTE: u64 = 64;

#[derive(Debug)]
pub(crate) struct Budget {
    memory: usize,
    steps: u64,
}

impl Budget {
    /// `memory`: bytes that may still be allocated. `input`: bytes of packet data to be read.
    pub fn new(memory: usize, input: usize) -> Self {
        Self {
            memory,
            steps: BASE_STEPS.saturating_add((input as u64).saturating_mul(STEPS_PER_BYTE)),
        }
    }

    /// Start over with `memory` bytes; the steps already taken still count.
    pub fn reset_memory(&mut self, memory: usize) {
        self.memory = memory;
    }

    /// Account for an allocation of `bytes`.
    pub fn alloc(&mut self, bytes: usize) -> Result<(), Error> {
        match self.memory.checked_sub(bytes) {
            Some(left) => {
                self.memory = left;
                Ok(())
            }
            None => Err(Error::LimitExceeded("decoder memory")),
        }
    }

    /// Count one unit of packet bookkeeping; `None` once the allowance is spent.
    pub fn step(&mut self) -> Option<()> {
        self.steps(1)
    }

    pub fn steps(&mut self, count: u64) -> Option<()> {
        self.steps = self.steps.checked_sub(count)?;
        Some(())
    }
}

/// `vec![value; len]`, but running out of memory is an error.
pub(crate) fn filled<T: Clone>(value: T, len: usize) -> Result<Vec<T>, Error> {
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| Error::LimitExceeded("system memory"))?;
    out.resize(len, value);
    Ok(out)
}
