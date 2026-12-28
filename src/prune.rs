//! Discard input data that cannot possibly influence the result of the queries.
//!
//! The dataflow computes, at every point in time, which crates' most recent
//! release depends (directly, or transitively through feature-aware dependency
//! resolution) on a release matching a query. The time-varying part of that
//! computation is expensive: every new release of a crate potentially changes
//! the resolution of every dependency on that crate from every version of every
//! other crate.
//!
//! Here we compute a static over-approximation of the dependency graph, which
//! ignores time and treats every dependency as possibly resolving to every
//! release whose version number matches the dependency's requirement. Anything
//! that cannot reach a release matching some query in this over-approximated
//! graph certainly cannot reach one in the real graph at any point in time, so
//! it is removed before constructing the dataflow.
//!
//! The things retained are:
//!
//!   - Dependencies whose requirement could resolve to a release which
//!     (statically) reaches a release matching a query. In transitive mode only
//!     dependencies capable of forming a transitive edge are considered for
//!     propagation, which are normal and build dependencies, plus any
//!     dependency whose crate is named by a `dep/feature` entry in the
//!     dependent's features.
//!
//!   - Dependencies of any kind whose requirement could resolve directly to a
//!     release matching a query, since direct dependencies are counted in both
//!     modes.
//!
//!   - All releases of every crate which either contains a release that can
//!     reach a query match, or has a retained dependency. All releases of such
//!     a crate are needed to evaluate dependency resolution and to determine
//!     which release of the crate is the most recent at each point in time.

use crate::dependency::DependencyKind;
use crate::id::{CrateId, VersionId};
use crate::version::VersionReq;
use crate::{DbDump, Query, Release};
use foldhash::{HashMap, HashMapExt as _, HashSet, HashSetExt as _};

struct Group {
    crate_id: CrateId,
    req: VersionReq,
    // Indices into releases of versions having a dependency in this group
    // which can form a transitive dependency edge.
    transitive_dependents: Vec<u32>,
    reachable: bool,
}

pub(crate) fn prune(db_dump: &mut DbDump, transitive: bool, queries: &[Query]) {
    let releases = &db_dump.releases;

    let mut version_index: HashMap<VersionId, u32> = HashMap::with_capacity(releases.len());
    let mut releases_by_crate: HashMap<CrateId, Vec<u32>> = HashMap::new();
    for (i, rel) in releases.iter().enumerate() {
        let i = u32::try_from(i).unwrap();
        version_index.insert(rel.id, i);
        releases_by_crate.entry(rel.crate_id).or_default().push(i);
    }

    let matches_query = |rel: &Release| {
        queries.iter().any(|query| {
            query.predicates.iter().any(|pred| {
                pred.crate_id == rel.crate_id && pred.req.is_none_or(|req| req.matches(&rel.num))
            })
        })
    };

    // Which crates a version enables a feature of, via `dep/feature` syntax.
    let mut feature_enables_crate: HashSet<(VersionId, CrateId)> = HashSet::new();
    if transitive {
        for rel in releases {
            for feature in rel.features.iter_ref() {
                for crate_feature in feature.enables {
                    if crate_feature.crate_id != rel.crate_id {
                        feature_enables_crate.insert((rel.id, crate_feature.crate_id));
                    }
                }
            }
        }
    }

    let mut group_index: HashMap<(CrateId, VersionReq), u32> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut groups_by_crate: HashMap<CrateId, Vec<u32>> = HashMap::new();
    let mut dep_group: Vec<Option<(u32, bool)>> = Vec::with_capacity(db_dump.dependencies.len());
    for dep in &db_dump.dependencies {
        let Some(&dependent) = version_index.get(&dep.version_id) else {
            // Dependency of a version that is not present (for example
            // yanked). It cannot be anybody's most recent release, nor a
            // resolution target.
            dep_group.push(None);
            continue;
        };
        let group = *group_index
            .entry((dep.crate_id, dep.req))
            .or_insert_with(|| {
                let group = u32::try_from(groups.len()).unwrap();
                groups.push(Group {
                    crate_id: dep.crate_id,
                    req: dep.req,
                    transitive_dependents: Vec::new(),
                    reachable: false,
                });
                groups_by_crate.entry(dep.crate_id).or_default().push(group);
                group
            });
        let forms_transitive_edge = transitive
            && match dep.kind {
                DependencyKind::Normal | DependencyKind::Build => true,
                DependencyKind::Dev => {
                    feature_enables_crate.contains(&(dep.version_id, dep.crate_id))
                }
            };
        if forms_transitive_edge {
            groups[group as usize].transitive_dependents.push(dependent);
        }
        dep_group.push(Some((group, forms_transitive_edge)));
    }
    drop(feature_enables_crate);
    drop(group_index);

    // Groups which could resolve directly to a release matching a query.
    let mut group_matches_query = vec![false; groups.len()];
    for (group, flag) in groups.iter().zip(&mut group_matches_query) {
        if let Some(candidates) = releases_by_crate.get(&group.crate_id) {
            *flag = candidates.iter().any(|&i| {
                let rel = &releases[i as usize];
                group.req.matches(&rel.num) && matches_query(rel)
            });
        }
    }

    // Reverse breadth-first search from the releases that match a query.
    let mut reachable = vec![false; releases.len()];
    if transitive {
        let mut stack = Vec::new();
        for (i, rel) in releases.iter().enumerate() {
            if matches_query(rel) {
                reachable[i] = true;
                stack.push(i as u32);
            }
        }
        while let Some(i) = stack.pop() {
            let rel = &releases[i as usize];
            let Some(crate_groups) = groups_by_crate.get(&rel.crate_id) else {
                continue;
            };
            for &group in crate_groups {
                let group = &mut groups[group as usize];
                if group.reachable || !group.req.matches(&rel.num) {
                    continue;
                }
                group.reachable = true;
                for &dependent in &group.transitive_dependents {
                    if !reachable[dependent as usize] {
                        reachable[dependent as usize] = true;
                        stack.push(dependent);
                    }
                }
            }
        }
    }

    let mut keep_crates: HashSet<CrateId> = HashSet::new();
    for (rel, reachable) in releases.iter().zip(&reachable) {
        if *reachable {
            keep_crates.insert(rel.crate_id);
        }
    }
    for query in queries {
        for pred in query.predicates.iter_ref() {
            keep_crates.insert(pred.crate_id);
        }
    }

    let mut dep_group = dep_group.into_iter();
    db_dump.dependencies.retain(|dep| {
        let Some((group, forms_transitive_edge)) = dep_group.next().unwrap() else {
            return false;
        };
        let keep = group_matches_query[group as usize]
            || forms_transitive_edge && groups[group as usize].reachable;
        if keep {
            let dependent = version_index[&dep.version_id];
            keep_crates.insert(releases[dependent as usize].crate_id);
        }
        keep
    });

    db_dump
        .releases
        .retain(|rel| keep_crates.contains(&rel.crate_id));
}
