//! Resource accounting: memory held, bitmap sizes and decoding work.

use std::cell::Cell;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::time::Instant;

use crate::Error;

/// Resource limits, checked before anything is allocated or decoded.
///
/// `max_pixels` also bounds the decoding time: the decoder gives up once it has done work equivalent
/// to decoding four bitmaps of `max_pixels` (plus a fixed allowance so that small limits stay usable).
/// With the default limits hostile data can take several seconds; a caller that knows the size of the
/// image can set a limit close to it.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum width × height of any bitmap: page, region, symbol, pattern or halftone grid.
    pub max_pixels: u64,
    /// Maximum memory held at any one time by the decoder, in bytes, the page included.
    pub max_alloc_bytes: u64,
    /// When to give up, however little is left to do: nobody waits for the page after that.
    pub until: Option<Instant>,
}

/// What the memory allocator needs for an allocation besides its contents, more or less.
const ALLOCATION: usize = 16;

/// Memory to charge for a `T` in an allocation of its own, which may be an `Rc`.
pub(crate) const fn boxed_size<T>() -> u64 {
    const COUNTS: usize = 2 * size_of::<usize>();
    (size_of::<T>() + COUNTS + ALLOCATION) as u64
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pixels: 1 << 28,
            max_alloc_bytes: 1 << 30,
            until: None,
        }
    }
}

/// Work done between two looks at the clock: some thousandths of a second.
const LOOK: u64 = 1 << 20;

/// Work every stream may use whatever `max_pixels` is, in the units of [`Budget::spend`].
const BASE_WORK: u64 = 1 << 26;

struct Inner {
    max_pixels: u64,
    max_bytes: u64,
    held: Cell<u64>,
    work: Cell<u64>,
    until: Option<Instant>,
    /// Work spent since the clock was last looked at.
    unseen: Cell<u64>,
    /// The clock said that the time was over.
    late: Cell<bool>,
}

/// Shared account of what a call to `decode` has used. Cloning gives another handle to the same account.
#[derive(Clone)]
pub(crate) struct Budget(Rc<Inner>);

impl Budget {
    pub fn new(limits: &Limits) -> Self {
        Self(Rc::new(Inner {
            max_pixels: limits.max_pixels,
            max_bytes: limits.max_alloc_bytes,
            held: Cell::new(0),
            work: Cell::new(
                limits
                    .max_pixels
                    .saturating_mul(4)
                    .saturating_add(BASE_WORK),
            ),
            until: limits.until,
            unseen: Cell::new(0),
            late: Cell::new(false),
        }))
    }

    /// Reserves `bytes` until the returned guard is dropped.
    pub fn hold(&self, bytes: u64) -> Result<Charge, Error> {
        let mut charge = Charge {
            budget: self.clone(),
            bytes: 0,
        };
        charge.add(bytes)?;
        Ok(charge)
    }

    /// Fails if `bytes` more could not be held right now.
    pub fn check_bytes(&self, bytes: u64) -> Result<(), Error> {
        if self.0.held.get().saturating_add(bytes) > self.0.max_bytes {
            return Err(Error::LimitExceeded("memory"));
        }
        Ok(())
    }

    /// Takes `units` from the work allowance. One unit is about the time to decode one pixel with
    /// arithmetic coding; what is charged for everything else comes from measuring it.
    pub fn spend(&self, units: u64) -> Result<(), Error> {
        if let Some(until) = self.0.until {
            let unseen = self.0.unseen.get().saturating_add(units);
            if unseen < LOOK {
                self.0.unseen.set(unseen);
            } else {
                self.0.unseen.set(0);
                if Instant::now() >= until {
                    // Leave nothing, so that the rest of the stream fails fast too.
                    self.0.work.set(0);
                    self.0.late.set(true);
                    return Err(Error::LimitExceeded("time"));
                }
            }
        }
        match self.0.work.get().checked_sub(units) {
            Some(left) => {
                self.0.work.set(left);
                Ok(())
            }
            None => {
                // Leave nothing, so that the rest of the stream fails fast too.
                self.0.work.set(0);
                Err(Error::LimitExceeded("decoding work"))
            }
        }
    }

    /// Whether the time was over before the work was: what there is then is not the page.
    pub fn late(&self) -> bool {
        self.0.late.get()
    }

    /// Fails, without spending anything, if `units` of work could not be spent.
    pub fn check_work(&self, units: u64) -> Result<(), Error> {
        if units > self.0.work.get() {
            return Err(Error::LimitExceeded("decoding work"));
        }
        Ok(())
    }

    /// Fails if a `width` × `height` bitmap is larger than allowed.
    pub fn check_pixels(&self, width: u32, height: u32) -> Result<(), Error> {
        if u64::from(width) * u64::from(height) > self.0.max_pixels {
            return Err(Error::LimitExceeded("bitmap size"));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn held(&self) -> u64 {
        self.0.held.get()
    }
}

/// Memory reserved in a [`Budget`]; returned to it on drop.
pub(crate) struct Charge {
    budget: Budget,
    bytes: u64,
}

impl Charge {
    pub fn add(&mut self, bytes: u64) -> Result<(), Error> {
        self.budget.check_bytes(bytes)?;
        let inner = &self.budget.0;
        inner.held.set(inner.held.get() + bytes);
        self.bytes += bytes;
        Ok(())
    }

    pub fn budget(&self) -> &Budget {
        &self.budget
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let inner = &self.budget.0;
        inner.held.set(inner.held.get().saturating_sub(self.bytes));
    }
}

/// A growable array whose memory is charged to a [`Budget`].
pub(crate) struct Held<T> {
    items: Vec<T>,
    charge: Charge,
}

impl<T> Held<T> {
    pub fn new(budget: &Budget) -> Self {
        Self {
            items: Vec::new(),
            charge: Charge {
                budget: budget.clone(),
                bytes: 0,
            },
        }
    }

    pub fn filled(value: T, len: usize, budget: &Budget) -> Result<Self, Error>
    where
        T: Clone,
    {
        let charge = budget.hold(Self::bytes(len))?;
        budget.spend(Self::writing_work(len))?;
        Ok(Self {
            items: vec![value; len],
            charge,
        })
    }

    pub fn push(&mut self, item: T) -> Result<(), Error> {
        self.make_room(1)?;
        self.items.push(item);
        Ok(())
    }

    /// Extends with copies of `value` up to `len` items; never shrinks.
    pub fn extend_to(&mut self, len: usize, value: T) -> Result<(), Error>
    where
        T: Clone,
    {
        if len > self.items.len() {
            let extra = len - self.items.len();
            self.make_room(extra)?;
            self.budget().spend(Self::writing_work(extra))?;
            self.items.resize(len, value);
        }
        Ok(())
    }

    pub fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }

    pub fn budget(&self) -> &Budget {
        self.charge.budget()
    }

    pub fn into_vec(self) -> Vec<T> {
        self.items
    }

    pub fn try_clone(&self) -> Result<Self, Error>
    where
        T: Clone,
    {
        let charge = self.budget().hold(Self::bytes(self.items.len()))?;
        self.budget().spend(Self::writing_work(self.items.len()))?;
        Ok(Self {
            items: self.items.clone(),
            charge,
        })
    }

    /// Makes room for `extra` items.
    ///
    /// The capacity doubles, or grows by an eighth if memory is running out. It never grows by just
    /// what is needed: adding items one by one would then copy the whole array each time.
    fn make_room(&mut self, extra: usize) -> Result<(), Error> {
        const NO_MEMORY: Error = Error::LimitExceeded("memory");
        let old = self.items.capacity();
        let needed = self.items.len().checked_add(extra).ok_or(NO_MEMORY)?;
        if needed <= old {
            return Ok(());
        }
        let budget = self.charge.budget().clone();
        budget.spend(Self::writing_work(old))?;
        let roomy = needed.max(old.saturating_mul(2)).max(8);
        let tight = needed.max(old.saturating_add(old / 8));
        // The old array is still there, and charged, while its items are copied to the new one.
        let target = [roomy, tight]
            .into_iter()
            .find(|&target| budget.check_bytes(Self::bytes(target)).is_ok())
            .ok_or(NO_MEMORY)?;
        self.charge.add(Self::bytes(target) - Self::bytes(old))?;
        self.items
            .try_reserve_exact(target - self.items.len())
            .map_err(|_| NO_MEMORY)
    }

    fn bytes(len: usize) -> u64 {
        (len as u64).saturating_mul(size_of::<T>() as u64)
    }

    /// The work of allocating and writing `len` items.
    fn writing_work(len: usize) -> u64 {
        8 + Self::bytes(len) / 64
    }
}

impl<T> Deref for Held<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.items
    }
}

impl<T> DerefMut for Held<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(max_pixels: u64, max_alloc_bytes: u64) -> Budget {
        Budget::new(&Limits {
            max_pixels,
            max_alloc_bytes,
            until: None,
        })
    }

    #[test]
    fn memory_is_returned_on_drop() {
        let budget = budget(1, 100);
        let first = budget.hold(60).unwrap();
        assert!(budget.hold(60).is_err());
        assert_eq!(budget.held(), 60);
        drop(first);
        assert_eq!(budget.held(), 0);
        assert!(budget.hold(100).is_ok());
    }

    #[test]
    fn held_arrays_charge_their_capacity() {
        let budget = budget(1, 1000);
        let mut array = Held::new(&budget);
        while array.push(0u8).is_ok() {
            assert_eq!(budget.held(), array.items.capacity() as u64);
        }
        // It stops when 1000 bytes cannot hold both the array and one an eighth larger.
        assert!((470..1000).contains(&array.len()), "{}", array.len());
        assert_eq!(array.push(0), Err(Error::LimitExceeded("memory")));
        drop(array);
        assert_eq!(budget.held(), 0);
    }

    #[test]
    fn arrays_grow_in_big_steps_when_memory_runs_out() {
        let budget = budget(1, 1_000_000);
        let mut array = Held::new(&budget);
        let mut steps = 0;
        let mut capacity = 0;
        while array.push(0u8).is_ok() {
            if array.items.capacity() != capacity {
                capacity = array.items.capacity();
                steps += 1;
            }
        }
        assert!(array.len() >= 470_000);
        assert!(steps < 30, "{steps}");
    }

    #[test]
    fn work_runs_out() {
        let budget = budget(0, 0);
        assert!(budget.check_work(BASE_WORK).is_ok());
        assert!(budget.check_work(BASE_WORK + 1).is_err());
        assert!(budget.spend(BASE_WORK - 1).is_ok());
        assert!(budget.spend(2).is_err());
        assert!(budget.spend(1).is_err());
    }
}
