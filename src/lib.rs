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
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unseparated_literal_suffix
)]
#![allow(unknown_lints, mismatched_lifetime_syntaxes)]

#[macro_use]
mod stream;

pub mod arena;
pub(crate) mod collect;
mod communication;
pub mod dependency;
pub mod feature;
pub(crate) mod hint;
pub mod id;
mod impls;
pub mod matrix;
pub(crate) mod max;
pub(crate) mod present;
mod prune;
pub mod timestamp;
pub mod version;

use crate::arena::Slice;
use crate::collect::{Collect, Emitter, ResultCollection};
use crate::dependency::DependencyKind;
use crate::feature::{
    DefaultFeatures, FeatureEnables, FeatureId, FeatureIter, FeatureNames, VersionFeature,
};
use crate::hint::TypeHint;
use crate::id::{CrateId, DependencyId, QueryId, VersionId};
use crate::matrix::Matrix;
use crate::max::MaxByKey;
use crate::present::Present;
use crate::timestamp::{DateTime, Duration};
use crate::version::{Version, VersionReq};
use atomic_take::AtomicTake;
use differential_dataflow::input::InputSession;
use differential_dataflow::operators::iterate::Variable;
use std::env;
use std::iter::once;
use std::net::TcpStream;
use std::sync::Arc;
use timely::communication::allocator::zero_copy::bytes_slab::BytesRefill;
use timely::communication::allocator::ProcessBuilder;
use timely::communication::AllocatorBuilder;
use timely::dataflow::operators::capture::EventWriter;
use timely::dataflow::{ProbeHandle, Scope};
use timely::logging::{BatchLogger, TimelyEventBuilder};
use timely::order::Product;
use timely::progress::Timestamp;
use timely::worker::{Config as WorkerConfig, Worker};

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

#[derive(Default)]
struct Input {
    db_dump: DbDump,
    queries: Vec<Query>,
}

pub fn run(mut db_dump: DbDump, jobs: usize, transitive: bool, queries: &[Query]) -> Matrix {
    prune::prune(&mut db_dump, transitive, queries);

    let num_queries = queries.len();
    let queries = queries.to_owned();
    let input = AtomicTake::new(Input { db_dump, queries });
    let collection = ResultCollection::<(QueryId, DateTime, isize)>::new();
    let results = collection.emitter();

    let refill = BytesRefill {
        logic: Arc::new(|_size| unreachable!()),
        limit: None,
    };
    let allocators = ProcessBuilder::new_typed_vector(jobs, refill, None)
        .into_iter()
        .map(AllocatorBuilder::Process)
        .collect();
    let other = Box::new(());
    timely::communication::initialize_from(allocators, other, move |allocator| {
        let mut worker = Worker::new(WorkerConfig::default(), allocator, None);
        set_timely_worker_log(&worker);

        let mut queries = InputSession::<DateTime, Query, Present>::new();
        let mut releases = InputSession::<DateTime, Release, Present>::new();
        let mut dependencies = InputSession::<DateTime, Dependency, Present>::new();
        let probe = ProbeHandle::new();

        worker.dataflow(|scope| {
            dataflow(
                scope,
                &mut queries,
                &mut releases,
                &mut dependencies,
                transitive,
                &probe,
                &results,
            );
        });

        let input = input.take().unwrap_or_default();

        for query in input.queries {
            queries.update(query, Present);
        }
        queries.close();

        for dep in input.db_dump.dependencies {
            dependencies.update(dep, Present);
        }
        dependencies.close();

        // Feed releases in chronological order, and periodically let the
        // dataflow catch up to the input before introducing more. This allows
        // arrangements to compact away history that is no longer observable,
        // rather than holding the complete multi-year history of every
        // intermediate collection in memory at once.
        let batch_size = batch_size();
        let mut pending = 0;
        for rel in input.db_dump.releases {
            if rel.created_at > *releases.time() {
                releases.advance_to(rel.created_at);
                if pending >= batch_size {
                    releases.flush();
                    while probe.less_than(releases.time()) {
                        worker.step();
                    }
                    pending = 0;
                }
            }
            releases.update(rel, Present);
            pending += 1;
        }
        releases.close();

        while worker.step_or_park(None) {}
    })
    .unwrap();

    let mut time = DateTime::minimum();
    let mut values = vec![0u32; num_queries];
    let mut matrix = Matrix::new(num_queries);
    collection.sort();
    for (i, (query_id, timestamp, diff)) in collection.into_iter().enumerate() {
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

fn batch_size() -> usize {
    env::var("CARGO_TALLY_BATCH")
        .ok()
        .and_then(|batch| batch.parse().ok())
        .unwrap_or(DEFAULT_BATCH_SIZE)
}

// Number of releases to introduce into the dataflow between each time that we
// wait for the computation to catch up with the input.
const DEFAULT_BATCH_SIZE: usize = 20000;

fn set_timely_worker_log(worker: &Worker) {
    let Some(addr) = env::var_os("TIMELY_WORKER_LOG_ADDR") else {
        return;
    };

    let stream = match TcpStream::connect(addr.to_str().unwrap()) {
        Ok(stream) => stream,
        Err(err) => panic!(
            "Could not connect logging stream to {addr}: {err}",
            addr = addr.display(),
        ),
    };

    worker
        .log_register()
        .unwrap()
        .insert::<TimelyEventBuilder, _>("timely", {
            let writer = EventWriter::new(stream);
            let mut logger = BatchLogger::new(writer);
            move |time, data| logger.publish_batch(time, data)
        });
}

fn dataflow(
    scope: Scope<DateTime>,
    queries: &mut InputSession<DateTime, Query, Present>,
    releases: &mut InputSession<DateTime, Release, Present>,
    dependencies: &mut InputSession<DateTime, Dependency, Present>,
    transitive: bool,
    probe: &ProbeHandle<DateTime>,
    results: &Emitter<(QueryId, DateTime, isize)>,
) {
    type queries<'a> = stream![Query; Present];
    let queries: queries = queries.to_collection(scope);

    type releases<'a> = stream![Release; Present];
    let releases: releases = releases.to_collection(scope);

    type dependencies<'a> = stream![Dependency; Present];
    let dependencies: dependencies = dependencies.to_collection(scope);

    // the version ids and version numbers that exist of each crate
    type releases_by_crate_id<'a> = stream![CrateId => (VersionId, Version); Present];
    let releases_by_crate_id: releases_by_crate_id = releases
        .clone()
        .map(|rel| (rel.crate_id, (rel.id, rel.num)));
    let releases_by_crate_id = releases_by_crate_id.arrange_by_key();

    // for each dependency spec, what release does it refer to currently?
    type resolved<'a> = stream![(CrateId, VersionReq) => VersionId; isize];
    let resolved: resolved = dependencies
        .clone()
        .map(|dep| (dep.crate_id, dep.req))
        .KV::<CrateId, VersionReq>()
        .join_core(
            releases_by_crate_id.clone(),
            |crate_id, req, (version_id, version)| {
                req.matches(version)
                    .then(|| ((*crate_id, *req), (version.clone(), *version_id)))
            },
        )
        .KV::<(CrateId, VersionReq), (Version, VersionId)>()
        .max_by_key()
        .KV::<(CrateId, VersionReq), (Version, VersionId)>()
        .map(|((crate_id, req), (_version, version_id))| ((crate_id, req), version_id));

    // releases that are the most recent of their crate
    type most_recent_crate_version<'a> = stream![VersionId; isize];
    let most_recent_crate_version: most_recent_crate_version = releases
        .clone()
        .map(|rel| {
            (
                rel.crate_id,
                (rel.num.pre.is_empty(), rel.created_at, rel.id),
            )
        })
        .KV::<CrateId, (bool, DateTime, VersionId)>()
        .max_by_key()
        .KV::<CrateId, (bool, DateTime, VersionId)>()
        .map(|(_crate_id, (_not_prerelease, _created_at, version_id))| version_id);
    let most_recent_crate_version = most_recent_crate_version.consolidate();

    // releases which can influence the result at a given time: the most
    // recent release of each crate, and any release which is the current
    // resolution of some dependency requirement. Outgoing dependency edges of
    // any other release are irrelevant, because nothing points to that release
    // and it is not counted, so they are excluded to avoid churning them
    // whenever the resolution of the release's dependencies changes.
    type active_releases<'a> = stream![VersionId; isize];
    let active_releases: active_releases = resolved
        .clone()
        .map(|((_crate_id, _req), version_id)| version_id)
        .concat(most_recent_crate_version.clone())
        .distinct();
    let active_releases = active_releases.arrange_by_self();
    let resolved = resolved.arrange_by_key();
    let most_recent_crate_version = most_recent_crate_version.arrange_by_self();

    type active_dependencies<'a> = stream![Dependency; isize];
    let active_dependencies: active_dependencies = dependencies
        .map(|dep| (dep.version_id, dep))
        .KV::<VersionId, Dependency>()
        .join_core(active_releases.clone(), |_version_id, dep, ()| Some(*dep));

    type active_release_details<'a> = stream![Release; isize];
    let releases: active_release_details = releases
        .map(|rel| (rel.id, rel))
        .KV::<VersionId, Release>()
        .join_core(active_releases, |_version_id, rel, ()| Some(rel.clone()));

    // full dependency graph across all versions of all crates
    type dependency_edges<'a> = stream![VersionId => VersionId; isize];
    let direct_dependency_edges: dependency_edges = active_dependencies
        .clone()
        .map(|dep| ((dep.crate_id, dep.req), dep.version_id))
        .KV::<(CrateId, VersionReq), VersionId>()
        .join_core(
            resolved.clone(),
            |(_crate_id, _req), from_version_id, to_version_id| {
                once((*from_version_id, *to_version_id))
            },
        );

    // releases that satisfy the predicate of each query
    type match_releases<'a> = stream![VersionId => QueryId; Present];
    let match_releases: match_releases = queries
        .flat_map(|query| {
            query
                .predicates
                .iter()
                .map(move |pred| (pred.crate_id, (query.id, pred.req)))
        })
        .KV::<CrateId, (QueryId, Option<VersionReq>)>()
        .join_core(
            releases_by_crate_id,
            |_crate_id, (query_id, version_req), (version_id, version)| {
                let matches = match version_req {
                    None => true,
                    Some(req) => req.matches(version),
                };
                matches.then_some((*version_id, *query_id))
            },
        );

    // releases that contribute into the result of each query
    type query_results<'a> = stream![VersionId => QueryId; isize];
    let mut query_results: query_results = direct_dependency_edges
        .join_core(
            most_recent_crate_version.clone(),
            |edge_from, edge_to, ()| once((*edge_to, *edge_from)),
        )
        .KV::<VersionId, VersionId>()
        .join_map(match_releases.clone(), |_edge_to, edge_from, query_id| {
            (*edge_from, *query_id)
        });

    if transitive {
        type dependency_edges<'a> = stream![VersionFeature => VersionFeature; isize];

        // dependency edges arising from an entry under [dependencies]
        let dep_dependency_edges: dependency_edges = active_dependencies
            .clone()
            .flat_map(|dep| match dep.kind {
                DependencyKind::Normal | DependencyKind::Build => Some((
                    (dep.crate_id, dep.req),
                    (
                        dep.version_id,
                        dep.feature_id,
                        dep.default_features,
                        dep.features,
                    ),
                )),
                DependencyKind::Dev => None,
            })
            .KV::<(CrateId, VersionReq), (VersionId, FeatureId, DefaultFeatures, Slice<FeatureId>)>(
            )
            .join_core(
                resolved.clone(),
                |(_crate_id, _req),
                 (version_id, feature_id, default_features, features),
                 resolved_version_id| {
                    let edge_from = VersionFeature {
                        version_id: *version_id,
                        feature_id: *feature_id,
                    };
                    let resolved_version_id = *resolved_version_id;
                    FeatureIter::new(*default_features, *features).map(move |feature_id| {
                        let edge_to = VersionFeature {
                            version_id: resolved_version_id,
                            feature_id,
                        };
                        (edge_from, edge_to)
                    })
                },
            );

        // dependency edges from crate feature enabling other feature of same crate
        let feature_intracrate_edges: dependency_edges = releases.clone().explode(|rel| {
            let version_id = rel.id;
            let crate_id = rel.crate_id;
            rel.features
                .iter()
                .flat_map(move |feature| {
                    let edge_from = VersionFeature {
                        version_id,
                        feature_id: feature.id,
                    };
                    feature
                        .enables
                        .into_iter()
                        .filter_map(move |crate_feature| {
                            if crate_feature.crate_id == crate_id {
                                let edge_to = VersionFeature {
                                    version_id,
                                    feature_id: crate_feature.feature_id,
                                };
                                Some((edge_from, edge_to))
                            } else {
                                None
                            }
                        })
                        .chain({
                            if feature.id == FeatureId::DEFAULT {
                                None
                            } else {
                                let edge_to = VersionFeature {
                                    version_id,
                                    feature_id: FeatureId::CRATE,
                                };
                                Some((edge_from, edge_to))
                            }
                        })
                })
                .chain({
                    let edge_from = VersionFeature {
                        version_id,
                        feature_id: FeatureId::DEFAULT,
                    };
                    let edge_to = VersionFeature {
                        version_id,
                        feature_id: FeatureId::CRATE,
                    };
                    once((edge_from, edge_to))
                })
                .map(|(edge_from, edge_to)| ((edge_from, edge_to), 1))
        });

        // dependency edges from crate feature enabling feature of other crate
        let feature_dependency_edges: dependency_edges = releases
            .flat_map(|rel| {
                let version_id = rel.id;
                let crate_id = rel.crate_id;
                rel.features.into_iter().flat_map(move |feature| {
                    // TODO: also handle `weak_enables`
                    // https://github.com/dtolnay/cargo-tally/issues/56
                    feature
                        .enables
                        .into_iter()
                        .filter_map(move |crate_feature| {
                            if crate_feature.crate_id == crate_id {
                                None
                            } else {
                                Some((
                                    (version_id, crate_feature.crate_id),
                                    (feature.id, crate_feature.feature_id),
                                ))
                            }
                        })
                })
            })
            .KV::<(VersionId, CrateId), (FeatureId, FeatureId)>()
            .join_map(
                active_dependencies
                    .map(|dep| ((dep.version_id, dep.crate_id), dep.req))
                    .KV::<(VersionId, CrateId), VersionReq>(),
                |(version_id, crate_id), (from_feature, to_feature), req| {
                    ((*crate_id, *req), (*version_id, *from_feature, *to_feature))
                },
            )
            .KV::<(CrateId, VersionReq), (VersionId, FeatureId, FeatureId)>()
            .join_core(
                resolved,
                |(_crate_id, _req),
                 (from_version_id, from_feature_id, to_feature_id),
                 to_version_id| {
                    let edge_from = VersionFeature {
                        version_id: *from_version_id,
                        feature_id: *from_feature_id,
                    };
                    let edge_to = VersionFeature {
                        version_id: *to_version_id,
                        feature_id: *to_feature_id,
                    };
                    Some((edge_from, edge_to))
                },
            );

        // full dependency graph across all versions of all crates
        let incoming_transitive_dependency_edges = dep_dependency_edges
            .concat(feature_intracrate_edges)
            .concat(feature_dependency_edges)
            .KV::<VersionFeature, VersionFeature>()
            .map_in_place(|edge| {
                let (edge_from, edge_to) = *edge;
                *edge = (edge_to, edge_from);
            })
            .KV::<VersionFeature, VersionFeature>()
            .arrange_by_key();

        // fixed point of transitive dependencies graph
        type addend_transitive_releases<'a> = stream![VersionId => QueryId; isize];
        let addend_transitive_releases: addend_transitive_releases = scope
            .iterative::<u16, _, _>(|nested| {
                let match_releases = match_releases
                    .KV::<VersionId, QueryId>()
                    .explode(|(version_id, query_id)| {
                        let version_feature = VersionFeature {
                            version_id,
                            feature_id: FeatureId::CRATE,
                        };
                        once(((version_feature, query_id), 1))
                    })
                    .KV::<VersionFeature, QueryId>()
                    .enter(nested);
                let summary = Product::new(Duration::default(), 1);
                let (variable, collection) = Variable::new_from(match_releases, summary);
                let result = collection
                    .clone()
                    .KV::<VersionFeature, QueryId>()
                    .join_core(
                        incoming_transitive_dependency_edges.enter(nested),
                        |_edge_to, query_id, edge_from| Some((*edge_from, *query_id)),
                    )
                    .KV::<VersionFeature, QueryId>()
                    .concat(collection)
                    .KV::<VersionFeature, QueryId>()
                    .distinct();
                variable.set(result.clone());
                result.leave(scope)
            })
            .KV::<VersionFeature, QueryId>()
            .map(|(version_feature, query_id)| (version_feature.version_id, query_id));

        query_results = addend_transitive_releases
            .join_core(most_recent_crate_version, |version_id, query_id, ()| {
                Some((*version_id, *query_id))
            })
            .KV::<VersionId, QueryId>()
            .concat(query_results);
    }

    query_results
        .distinct()
        .map(|(_version_id, query_id)| query_id)
        .consolidate()
        .probe_with(probe)
        .collect_into(results);
}
