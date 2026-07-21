//! Parallel-iterator seam: rayon when the `parallel` feature is on, serial
//! stand-ins when it's off (wasm32 has no threads).
//!
//! Call sites write `use crate::parallel::*;` and the same
//! `par_iter`/`into_par_iter` chains compile either way. The serial side
//! implements exactly the adapter surface this crate uses — `map`, `zip`,
//! `enumerate`, `collect`, and `fold(..).reduce(..)` — nothing more.

#[cfg(feature = "parallel")]
pub use rayon::prelude::*;

#[cfg(not(feature = "parallel"))]
pub use serial::*;

// Which adapters are live depends on the feature set (batch is the only
// `zip`/`enumerate` user and it's cli-gated), so don't warn per-combination.
#[cfg(not(feature = "parallel"))]
#[allow(dead_code)]
mod serial {
    /// Serial stand-in for rayon's parallel iterators.
    pub struct SerialIter<I>(I);

    /// `into_par_iter()` for owned collections and ranges.
    pub trait IntoParallelIterator: IntoIterator + Sized {
        fn into_par_iter(self) -> SerialIter<Self::IntoIter> {
            SerialIter(self.into_iter())
        }
    }

    impl<T: IntoIterator> IntoParallelIterator for T {}

    /// `par_iter()` for anything iterable by reference.
    pub trait IntoParallelRefIterator<'a> {
        type Iter: Iterator;
        fn par_iter(&'a self) -> SerialIter<Self::Iter>;
    }

    impl<'a, C: 'a + ?Sized> IntoParallelRefIterator<'a> for C
    where
        &'a C: IntoIterator,
    {
        type Iter = <&'a C as IntoIterator>::IntoIter;
        fn par_iter(&'a self) -> SerialIter<Self::Iter> {
            SerialIter(self.into_iter())
        }
    }

    impl<I: Iterator> SerialIter<I> {
        pub fn map<B, F: FnMut(I::Item) -> B>(self, f: F) -> SerialIter<std::iter::Map<I, F>> {
            SerialIter(self.0.map(f))
        }

        pub fn zip<J: Iterator>(self, other: SerialIter<J>) -> SerialIter<std::iter::Zip<I, J>> {
            SerialIter(self.0.zip(other.0))
        }

        pub fn enumerate(self) -> SerialIter<std::iter::Enumerate<I>> {
            SerialIter(self.0.enumerate())
        }

        pub fn collect<B: FromIterator<I::Item>>(self) -> B {
            self.0.collect()
        }

        /// Rayon folds per worker and reduces the partials; serially there is
        /// exactly one partial, so `reduce` afterwards just unwraps it.
        pub fn fold<T, ID, F>(self, identity: ID, fold_op: F) -> SerialFold<T>
        where
            ID: FnOnce() -> T,
            F: FnMut(T, I::Item) -> T,
        {
            SerialFold(self.0.fold(identity(), fold_op))
        }
    }

    /// Result of a serial `fold`; `reduce` returns the single accumulator.
    pub struct SerialFold<T>(T);

    impl<T> SerialFold<T> {
        pub fn reduce<ID: FnOnce() -> T, F: FnOnce(T, T) -> T>(self, _identity: ID, _op: F) -> T {
            self.0
        }
    }
}
