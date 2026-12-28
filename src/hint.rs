use differential_dataflow::collection::vec::Collection;
use differential_dataflow::difference::Semigroup;
use timely::progress::Timestamp;

#[allow(non_snake_case)]
pub(crate) trait TypeHint: Sized {
    type Element;

    fn T<D>(self) -> Self
    where
        Self: TypeHint<Element = D>,
    {
        self
    }

    fn KV<K, V>(self) -> Self
    where
        Self: TypeHint<Element = (K, V)>,
    {
        self
    }
}

impl<T, D, R> TypeHint for Collection<'_, T, D, R>
where
    T: Timestamp,
    R: Semigroup,
{
    type Element = D;
}

impl<T, D, R> TypeHint for &Collection<'_, T, D, R>
where
    T: Timestamp,
    R: Semigroup,
{
    type Element = D;
}
