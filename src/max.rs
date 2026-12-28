use crate::hint::TypeHint;
use crate::present::Present;
use differential_dataflow::collection::vec::Collection;
use differential_dataflow::difference::{IsZero, Multiply, Semigroup};
use differential_dataflow::lattice::Lattice;
use differential_dataflow::operators::CountTotal;
use std::fmt::Debug;
use std::hash::Hash;
use std::iter::once;
use timely::order::TotalOrder;
use timely::progress::Timestamp;

pub(crate) trait MaxByKey<'scope, T, K, V, R>
where
    T: Timestamp,
{
    fn max_by_key(self) -> Collection<'scope, T, (K, V), isize>;
}

impl<'scope, T, K, V, R> MaxByKey<'scope, T, K, V, R> for Collection<'scope, T, (K, V), R>
where
    T: Timestamp + TotalOrder + Lattice,
    K: differential_dataflow::ExchangeData + Hash,
    V: differential_dataflow::Data + Send,
    R: Semigroup + 'static,
    Max<V>: Multiply<R, Output = Max<V>>,
{
    fn max_by_key(self) -> Collection<'scope, T, (K, V), isize> {
        self.explode(|(key, value)| once((key, Max { value })))
            .T::<K>()
            .count_total()
            .KV::<K, Max<V>>()
            .map(|(key, max)| (key, max.value))
    }
}

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq, Debug)]
pub(crate) struct Max<T> {
    value: T,
}

impl<T> Multiply<Present> for Max<T> {
    type Output = Self;

    fn multiply(self, rhs: &Present) -> Self::Output {
        let _ = rhs;
        self
    }
}

impl<T> Semigroup for Max<T>
where
    T: Ord + Clone + Debug + 'static,
{
    fn plus_equals(&mut self, rhs: &Self) {
        if self.value < rhs.value {
            self.value = rhs.value.clone();
        }
    }
}

impl<T> IsZero for Max<T>
where
    T: Ord + Clone + Debug + 'static,
{
    fn is_zero(&self) -> bool {
        false
    }
}
