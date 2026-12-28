#![deny(unsafe_op_in_unsafe_fn)]
#![allow(non_camel_case_types)]
#![allow(
    clippy::arc_with_non_send_sync, // https://github.com/rust-lang/rust-clippy/issues/11076
    clippy::borrow_as_ptr,
    clippy::borrowed_box,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_ptr_alignment,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::elidable_lifetime_names,
    clippy::into_iter_without_iter,
    clippy::items_after_statements,
    clippy::iter_not_returning_iterator, // https://github.com/rust-lang/rust-clippy/issues/8285
    clippy::let_underscore_untyped,
    clippy::mismatching_type_param_order, // https://github.com/rust-lang/rust-clippy/issues/8962
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions,
    clippy::must_use_candidate,
    clippy::needless_lifetimes,
    clippy::needless_pass_by_value,
    clippy::significant_drop_in_scrutinee,
    clippy::struct_field_names,
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unseparated_literal_suffix
)]
#![allow(unknown_lints, mismatched_lifetime_syntaxes)]

pub mod arena;
pub mod dependency;
pub mod feature;
pub mod id;
mod intervals;
pub mod matrix;
mod tally;
pub mod timestamp;
pub mod version;

use crate::arena::Slice;
use crate::dependency::DependencyKind;
use crate::feature::{DefaultFeatures, FeatureEnables, FeatureId, FeatureNames};
use crate::id::{CrateId, DependencyId, QueryId, VersionId};
use crate::matrix::Matrix;
use crate::timestamp::DateTime;
use crate::version::{Version, VersionReq};

#[derive(Default)]
pub struct DbDump {
    pub releases: Vec<Release>,
    pub dependencies: Vec<Dependency>,
    pub features: FeatureNames,
}

#[derive(Clone, Debug)]
pub struct Release {
    pub id: VersionId,
    pub crate_id: CrateId,
    pub num: Version,
    pub created_at: DateTime,
    pub features: Slice<FeatureEnables>,
}

#[derive(Copy, Clone, Debug)]
pub struct Dependency {
    pub id: DependencyId,
    pub version_id: VersionId,
    pub crate_id: CrateId,
    pub req: VersionReq,
    pub feature_id: FeatureId,
    pub default_features: DefaultFeatures,
    pub features: Slice<FeatureId>,
    pub kind: DependencyKind,
}

#[derive(Copy, Clone, Debug)]
pub struct Query {
    pub id: QueryId,
    pub predicates: Slice<Predicate>,
}

#[derive(Copy, Clone, Debug)]
pub struct Predicate {
    pub crate_id: CrateId,
    pub req: Option<VersionReq>,
}

pub fn run(db_dump: DbDump, jobs: usize, transitive: bool, queries: &[Query]) -> Matrix {
    let num_queries = queries.len();
    let results = tally::run(&db_dump, jobs, transitive, queries);
    drop(db_dump);

    let mut time = DateTime::minimum();
    let mut values = vec![0u32; num_queries];
    let mut matrix = Matrix::new(num_queries);
    for (i, (query_id, timestamp, diff)) in results.into_iter().enumerate() {
        if timestamp > time {
            if i > 0 {
                matrix.push(time, values.clone());
            }
            time = timestamp;
        }
        let cell = &mut values[query_id.0 as usize];
        if diff > 0 {
            *cell += diff as u32;
        } else {
            *cell = cell.checked_sub(-diff as u32).expect("value went negative");
        }
    }
    if match matrix.iter().next_back() {
        Some((_timestamp, last)) => values != **last,
        None => values.iter().any(|&n| n != 0),
    } {
        matrix.push(time, values);
    }
    matrix
}
