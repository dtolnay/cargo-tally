macro_rules! stream {
    ($k:ty => $v:ty; $r:ty) => {
        stream![($k, $v); $r]
    };
    ($d:ty; $r:ty) => {
        differential_dataflow::collection::vec::Collection<
            'a,
            crate::timestamp::DateTime,
            $d,
            $r,
        >
    };
}
