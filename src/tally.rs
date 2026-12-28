//! Computation of query results over time.
//!
//! # Model
//!
//! Time advances through the creation timestamps of all releases. At any
//! point in time:
//!
//!   - Each dependency requirement `(crate, req)` resolves to the greatest
//!     already published release of that crate matching the requirement.
//!
//!   - The most recent release of each crate is its newest non-prerelease, or
//!     newest prerelease if the crate has only prereleases.
//!
//!   - A query's value is the number of crates whose most recent release
//!     depends on a release matching the query. In direct mode, that means a
//!     dependency of any kind resolving to a matching release. In transitive
//!     mode, it additionally includes every release whose feature-aware
//!     transitive dependency graph (following normal and build dependencies,
//!     and `dep/feature` enables) reaches a matching release, including the
//!     matching releases themselves.
//!
//! # Approach
//!
//! Rather than recomputing anything at each point in time, every quantity is
//! represented as a function of time: for each (release, feature) node we
//! compute the set of time intervals during which that node reaches a match.
//! Each dependency requirement's resolution is a step function of time (its
//! "timeline"), and the reachability of a node is the union over its outgoing
//! edges of the target node's reachability restricted to the intervals during
//! which the edge points to that target. Because all of these operations are
//! pointwise in time, the least fixed point over interval sets is exactly the
//! per-instant least fixed point, i.e. the reachability at every instant.
//!
//! Crates are processed in topological order of the static crate dependency
//! graph (dependencies first), using its strongly connected components. A crate
//! that is not part of a dependency cycle is visited exactly once, after all of
//! the crates it depends on have been finalized. Within a cycle, crates are
//! revisited until nothing changes.
//!
//! Memory usage is proportional to the size of the input plus the set of nodes
//! which reach a match, rather than to the history of every intermediate
//! relation.

use super::intervals::{Intervals, Time, FOREVER};
use crate::dependency::DependencyKind;
use crate::feature::{FeatureId, FeatureIter};
use crate::id::{CrateId, QueryId, VersionId};
use crate::timestamp::DateTime;
use crate::version::VersionReq;
use crate::{DbDump, Query, Release};
use foldhash::{HashMap, HashMapExt as _, HashSet, HashSetExt as _};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;

type Rel = u32; // index into db_dump.releases
type Krate = u32; // dense crate index
type Group = u32; // dense index of distinct (crate, req)

const NONE: u32 = u32::MAX;

/// Compressed sparse row adjacency: the neighbors of `i` are
/// `values[offsets[i]..offsets[i + 1]]`.
struct Csr<T> {
    offsets: Vec<u32>,
    values: Vec<T>,
}

impl<T: Copy> Csr<T> {
    /// Counting sort, in two passes over `pairs`, to avoid materializing the
    /// list of pairs. Values with the same key retain their relative order.
    fn build<I>(len: usize, fill: T, pairs: impl Fn() -> I) -> Self
    where
        I: Iterator<Item = (u32, T)>,
    {
        let mut offsets = vec![0u32; len + 1];
        for (key, _value) in pairs() {
            offsets[key as usize + 1] += 1;
        }
        for i in 0..len {
            offsets[i + 1] += offsets[i];
        }
        let mut cursor = offsets[..len].to_vec();
        let mut values = vec![fill; offsets[len] as usize];
        for (key, value) in pairs() {
            let cursor = &mut cursor[key as usize];
            values[*cursor as usize] = value;
            *cursor += 1;
        }
        Csr { offsets, values }
    }

    fn get(&self, i: u32) -> &[T] {
        let start = self.offsets[i as usize] as usize;
        let end = self.offsets[i as usize + 1] as usize;
        &self.values[start..end]
    }
}

/// An edge arising from a crate feature enabling a feature of a dependency,
/// i.e. `[features] from = ["dependency/to"]`.
#[derive(Copy, Clone)]
struct FeatureEdge {
    rel: Rel,
    from: FeatureId,
    to: FeatureId,
}

struct Index<'a> {
    releases: &'a [Release],
    times: Vec<DateTime>,
    rel_time: Vec<Time>,
    rel_crate: Vec<Krate>,
    /// Interval during which each release is the most recent of its crate.
    latest: Vec<(Time, Time)>,
    crate_index: HashMap<CrateId, Krate>,
    /// Releases of each crate, sorted by time.
    crate_releases: Csr<Rel>,
    groups: Vec<(Krate, VersionReq)>,
    crate_groups: Csr<Group>,
    /// Dependencies in each group, as (dependent release, index into
    /// db_dump.dependencies).
    group_deps: Csr<(Rel, u32)>,
    group_feature_edges: Csr<FeatureEdge>,
    /// Topological rank of each crate's strongly connected component in the
    /// transitive dependency graph; dependencies have lower rank.
    crate_rank: Vec<u32>,
}

pub(crate) fn run(
    db_dump: &DbDump,
    jobs: usize,
    transitive: bool,
    queries: &[Query],
) -> Vec<(QueryId, DateTime, isize)> {
    let index = Index::new(db_dump, transitive);

    let next_query = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let threads = jobs.clamp(1, queries.len().max(1));
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next_query.fetch_add(1, Ordering::Relaxed);
                let Some(query) = queries.get(i) else {
                    break;
                };
                let events = index.evaluate(db_dump, query, transitive);
                results.lock().unwrap().extend(events);
            });
        }
    });
    let mut results = results.into_inner().unwrap();

    results.sort_by_key(|&(query_id, time, _diff)| (time, query_id));
    let mut consolidated = Vec::with_capacity(results.len());
    for (query_id, time, diff) in results {
        match consolidated.last_mut() {
            Some((last_query_id, last_time, last_diff))
                if (*last_time, *last_query_id) == (time, query_id) =>
            {
                *last_diff += diff;
            }
            _ => consolidated.push((query_id, time, diff)),
        }
    }
    consolidated
        .into_iter()
        .filter(|&(_, _, diff)| diff != 0)
        .map(|(query_id, time, diff)| (query_id, index.times[time as usize], diff))
        .collect()
}

impl<'a> Index<'a> {
    fn new(db_dump: &'a DbDump, transitive: bool) -> Self {
        let releases = &db_dump.releases[..];
        let num_releases = u32::try_from(releases.len()).unwrap();

        // Map timestamps to dense time indices.
        let mut by_time: Vec<Rel> = (0..num_releases).collect();
        by_time.sort_by_key(|&rel| releases[rel as usize].created_at);
        let mut times = Vec::new();
        let mut rel_time = vec![0; releases.len()];
        for &rel in &by_time {
            let created_at = releases[rel as usize].created_at;
            if times.last() != Some(&created_at) {
                times.push(created_at);
            }
            rel_time[rel as usize] = u32::try_from(times.len() - 1).unwrap();
        }

        let mut crate_index = HashMap::new();
        let mut version_index = HashMap::with_capacity(releases.len());
        let mut rel_crate = Vec::with_capacity(releases.len());
        for (rel, release) in releases.iter().enumerate() {
            let next = u32::try_from(crate_index.len()).unwrap();
            let krate = *crate_index.entry(release.crate_id).or_insert(next);
            rel_crate.push(krate);
            version_index.insert(release.id, rel as Rel);
        }
        let num_crates = crate_index.len();

        let crate_releases = Csr::build(num_crates, 0, || {
            by_time.iter().map(|&rel| (rel_crate[rel as usize], rel))
        });
        drop(by_time);

        // Most recent release of each crate over time.
        let mut latest = vec![(FOREVER, FOREVER); releases.len()];
        for krate in 0..num_crates as Krate {
            let mut best: Option<Rel> = None;
            let key = |rel: Rel| {
                let release = &releases[rel as usize];
                (release.num.pre.is_empty(), release.created_at, release.id)
            };
            for_each_time_group(crate_releases.get(krate), &rel_time, |time, rels| {
                let prev = best;
                for &rel in rels {
                    if best.is_none_or(|best| key(rel) > key(best)) {
                        best = Some(rel);
                    }
                }
                if best != prev {
                    if let Some(prev) = prev {
                        latest[prev as usize].1 = time;
                    }
                    latest[best.unwrap() as usize].0 = time;
                }
            });
        }

        // Group dependencies by (crate, req).
        let mut group_index: HashMap<(Krate, VersionReq), Group> = HashMap::new();
        let mut groups = Vec::new();
        let mut dep_group = Vec::with_capacity(db_dump.dependencies.len());
        for dep in &db_dump.dependencies {
            let (true, Some(&krate)) = (
                version_index.contains_key(&dep.version_id),
                crate_index.get(&dep.crate_id),
            ) else {
                // Either a dependency of a release that does not exist (for
                // example yanked), or a dependency on a crate with no releases.
                dep_group.push(NONE);
                continue;
            };
            let group = *group_index.entry((krate, dep.req)).or_insert_with(|| {
                groups.push((krate, dep.req));
                u32::try_from(groups.len() - 1).unwrap()
            });
            dep_group.push(group);
        }
        drop(group_index);

        let crate_groups = Csr::build(num_crates, 0, || {
            groups
                .iter()
                .enumerate()
                .map(|(group, &(krate, _req))| (krate, group as Group))
        });

        let group_deps = Csr::build(groups.len(), (0, 0), || {
            db_dump
                .dependencies
                .iter()
                .zip(&dep_group)
                .enumerate()
                .filter(|(_, (_, &group))| group != NONE)
                .map(|(i, (dep, &group))| {
                    let rel = version_index[&dep.version_id];
                    (group, (rel, i as u32))
                })
        });

        // Edges from `[features] from = ["dependency/to"]`. These pass through
        // every dependency of the release on the named crate.
        let mut group_feature_edges = Vec::new();
        if transitive {
            let mut enables: HashMap<(VersionId, CrateId), Vec<(FeatureId, FeatureId)>> =
                HashMap::new();
            for release in releases {
                for feature in release.features.iter_ref() {
                    for crate_feature in feature.enables {
                        if crate_feature.crate_id != release.crate_id {
                            enables
                                .entry((release.id, crate_feature.crate_id))
                                .or_default()
                                .push((feature.id, crate_feature.feature_id));
                        }
                    }
                }
            }
            for (dep, &group) in db_dump.dependencies.iter().zip(&dep_group) {
                if group == NONE {
                    continue;
                }
                if let Some(enables) = enables.get(&(dep.version_id, dep.crate_id)) {
                    let rel = version_index[&dep.version_id];
                    for &(from, to) in enables {
                        group_feature_edges.push((group, FeatureEdge { rel, from, to }));
                    }
                }
            }
        }
        let group_feature_edges = Csr::build(
            groups.len(),
            FeatureEdge {
                rel: 0,
                from: FeatureId::CRATE,
                to: FeatureId::CRATE,
            },
            || group_feature_edges.iter().copied(),
        );
        drop(dep_group);
        drop(version_index);

        // Strongly connected components of the crate graph along transitive
        // edges, in topological order with dependencies first.
        let crate_rank = if transitive {
            let mut edges = Vec::new();
            let mut dependents = Vec::new();
            for krate in 0..num_crates as Krate {
                for &group in crate_groups.get(krate) {
                    for &(rel, i) in group_deps.get(group) {
                        if forms_transitive_edge(db_dump.dependencies[i as usize].kind) {
                            dependents.push(rel_crate[rel as usize]);
                        }
                    }
                    for edge in group_feature_edges.get(group) {
                        dependents.push(rel_crate[edge.rel as usize]);
                    }
                }
                dependents.sort_unstable();
                dependents.dedup();
                edges.extend(dependents.drain(..).map(|dependent| (dependent, krate)));
            }
            let graph = Csr::build(num_crates, 0, || edges.iter().copied());
            drop(edges);
            scc_ranks(&graph)
        } else {
            Vec::new()
        };

        Index {
            releases,
            times,
            rel_time,
            rel_crate,
            latest,
            crate_index,
            crate_releases,
            groups,
            crate_groups,
            group_deps,
            group_feature_edges,
            crate_rank,
        }
    }

    /// Resolution of a dependency requirement over time, as a list of
    /// `(start, end, release)`.
    fn timeline(&self, group: Group) -> Vec<(Time, Time, Rel)> {
        let (krate, req) = self.groups[group as usize];
        let mut timeline: Vec<(Time, Time, Rel)> = Vec::new();
        let mut best: Option<Rel> = None;
        let key = |rel: Rel| {
            let release = &self.releases[rel as usize];
            (&release.num, release.id)
        };
        for_each_time_group(
            self.crate_releases.get(krate),
            &self.rel_time,
            |time, rels| {
                let prev = best;
                for &rel in rels {
                    if req.matches(&self.releases[rel as usize].num)
                        && best.is_none_or(|best| key(rel) > key(best))
                    {
                        best = Some(rel);
                    }
                }
                if best != prev {
                    if let Some(last) = timeline.last_mut() {
                        last.1 = time;
                    }
                    timeline.push((time, FOREVER, best.unwrap()));
                }
            },
        );
        timeline
    }

    fn matches(&self, query: &Query, rel: Rel) -> bool {
        let release = &self.releases[rel as usize];
        query.predicates.iter_ref().any(|pred| {
            pred.crate_id == release.crate_id
                && pred.req.is_none_or(|req| req.matches(&release.num))
        })
    }

    fn query_crates(&self, query: &Query) -> Vec<Krate> {
        let mut crates: Vec<Krate> = query
            .predicates
            .iter_ref()
            .filter_map(|pred| self.crate_index.get(&pred.crate_id).copied())
            .collect();
        crates.sort_unstable();
        crates.dedup();
        crates
    }

    fn evaluate(
        &self,
        db_dump: &DbDump,
        query: &Query,
        transitive: bool,
    ) -> Vec<(QueryId, Time, isize)> {
        let mut state = State {
            reach: vec![Vec::new(); self.releases.len()],
            touched: Vec::new(),
        };
        let query_crates = self.query_crates(query);

        // Direct dependencies of any kind resolving to a matching release.
        let mut direct: HashMap<Rel, Intervals> = HashMap::new();
        for &krate in &query_crates {
            for &group in self.crate_groups.get(krate) {
                let mut matching = Intervals::new();
                for (start, end, rel) in self.timeline(group) {
                    if self.matches(query, rel) {
                        matching.insert(start, end);
                    }
                }
                if matching.is_empty() {
                    continue;
                }
                for &(rel, _i) in self.group_deps.get(group) {
                    let restricted = matching.intersect(self.rel_time[rel as usize], FOREVER);
                    if !restricted.is_empty() {
                        direct.entry(rel).or_default().union_with(&restricted);
                    }
                }
            }
        }

        if transitive {
            self.propagate(db_dump, query, &query_crates, &mut state);
        }

        let mut events = Vec::new();
        let mut emit = |rel: Rel, mut intervals: Intervals| {
            let (start, end) = self.latest[rel as usize];
            intervals = intervals.intersect(start, end);
            for (start, end) in intervals.iter() {
                events.push((query.id, start, 1));
                if end != FOREVER {
                    events.push((query.id, end, -1));
                }
            }
        };
        for &rel in &state.touched {
            let mut intervals = direct.remove(&rel).unwrap_or_default();
            for (_feature, reach) in &state.reach[rel as usize] {
                intervals.union_with(reach);
            }
            emit(rel, intervals);
        }
        for (rel, intervals) in direct {
            emit(rel, intervals);
        }
        events
    }

    fn propagate(
        &self,
        db_dump: &DbDump,
        query: &Query,
        query_crates: &[Krate],
        state: &mut State,
    ) {
        let mut queued = vec![false; self.crate_releases.offsets.len() - 1];
        let mut heap = BinaryHeap::new();

        // Every release matching the query reaches itself.
        for &krate in query_crates {
            for &rel in self.crate_releases.get(krate) {
                if self.matches(query, rel) {
                    let since = Intervals::from_range(self.rel_time[rel as usize], FOREVER);
                    state.add(rel, FeatureId::CRATE, &since);
                }
            }
            queued[krate as usize] = true;
            heap.push(Reverse((self.crate_rank[krate as usize], krate)));
        }

        let mut component = Vec::new();
        let mut in_component = HashSet::new();
        while let Some(Reverse((rank, krate))) = heap.pop() {
            component.clear();
            in_component.clear();
            component.push(krate);
            in_component.insert(krate);
            while let Some(&Reverse((next_rank, next))) = heap.peek() {
                if next_rank != rank {
                    break;
                }
                heap.pop();
                component.push(next);
                in_component.insert(next);
            }

            // Iterate to a fixed point within the strongly connected
            // component. For crates not involved in a cycle, this is a single
            // pass.
            loop {
                let mut changed_within = false;
                let mut i = 0;
                while let Some(&krate) = component.get(i) {
                    i += 1;
                    for &rel in self.crate_releases.get(krate) {
                        self.intracrate_closure(rel, state);
                    }
                    self.push_to_dependents(db_dump, krate, state, |dependent| {
                        let dependent_rank = self.crate_rank[dependent as usize];
                        if dependent_rank == rank {
                            changed_within = true;
                            if in_component.insert(dependent) {
                                component.push(dependent);
                            }
                        } else if !queued[dependent as usize] {
                            debug_assert!(dependent_rank > rank);
                            queued[dependent as usize] = true;
                            heap.push(Reverse((dependent_rank, dependent)));
                        }
                    });
                }
                if !changed_within {
                    break;
                }
            }
            for &krate in &component {
                queued[krate as usize] = true;
            }
        }
    }

    /// Propagate reachability among the features of a single release:
    ///
    ///   - every feature, and `default`, enables the crate itself;
    ///   - a feature enables the same-crate features it lists.
    fn intracrate_closure(&self, rel: Rel, state: &mut State) {
        if state.reach[rel as usize].is_empty() {
            return;
        }
        let release = &self.releases[rel as usize];

        // (enabled, enabler) pairs, i.e. reversed edges.
        let mut reverse_edges = vec![(FeatureId::CRATE, FeatureId::DEFAULT)];
        for feature in release.features.iter_ref() {
            for crate_feature in feature.enables {
                if crate_feature.crate_id == release.crate_id {
                    reverse_edges.push((crate_feature.feature_id, feature.id));
                }
            }
            if feature.id != FeatureId::DEFAULT {
                reverse_edges.push((FeatureId::CRATE, feature.id));
            }
        }
        reverse_edges.sort_unstable();
        reverse_edges.dedup();

        let mut worklist: Vec<FeatureId> = state.reach[rel as usize]
            .iter()
            .map(|(feature, _)| *feature)
            .collect();
        while let Some(enabled) = worklist.pop() {
            let Some(reach) = state.get(rel, enabled).cloned() else {
                continue;
            };
            let lo = reverse_edges.partition_point(|&(to, _)| to < enabled);
            for &(to, enabler) in &reverse_edges[lo..] {
                if to != enabled {
                    break;
                }
                if state.add(rel, enabler, &reach) {
                    worklist.push(enabler);
                }
            }
        }
    }

    /// Push reachability of the releases of `krate` to every release having a
    /// dependency on `krate`, according to how each dependency resolves over
    /// time.
    fn push_to_dependents(
        &self,
        db_dump: &DbDump,
        krate: Krate,
        state: &mut State,
        mut on_change: impl FnMut(Krate),
    ) {
        let mut memo: HashMap<(bool, &[FeatureId]), Intervals> = HashMap::new();
        for &group in self.crate_groups.get(krate) {
            let deps = self.group_deps.get(group);
            let feature_edges = self.group_feature_edges.get(group);
            if feature_edges.is_empty()
                && !deps
                    .iter()
                    .any(|&(_, i)| forms_transitive_edge(db_dump.dependencies[i as usize].kind))
            {
                continue;
            }

            let timeline = self.timeline(group);
            if timeline
                .iter()
                .all(|&(_, _, rel)| state.reach[rel as usize].is_empty())
            {
                continue;
            }

            // The times during which this group's resolution reaches a match
            // through the given features of the resolved release.
            let reach_through = |features: &mut dyn Iterator<Item = FeatureId>, state: &State| {
                let features: Vec<FeatureId> = features.collect();
                let mut intervals = Intervals::new();
                for &(start, end, rel) in &timeline {
                    for &feature in &features {
                        if let Some(reach) = state.get(rel, feature) {
                            reach.intersect_into(start, end, &mut intervals);
                        }
                    }
                }
                intervals
            };

            memo.clear();
            for &(rel, i) in deps {
                let dep = &db_dump.dependencies[i as usize];
                if !forms_transitive_edge(dep.kind) {
                    continue;
                }
                let key = (dep.default_features.0, dep.features.as_slice());
                memo.entry(key).or_insert_with(|| {
                    let mut features = FeatureIter::new(dep.default_features, dep.features);
                    reach_through(&mut features, state)
                });
                let intervals = &memo[&key];
                if intervals.is_empty() {
                    continue;
                }
                let restricted = intervals.intersect(self.rel_time[rel as usize], FOREVER);
                if state.add(rel, dep.feature_id, &restricted) {
                    on_change(self.rel_crate[rel as usize]);
                }
            }

            let mut memo: HashMap<FeatureId, Intervals> = HashMap::new();
            for edge in feature_edges {
                let intervals = memo
                    .entry(edge.to)
                    .or_insert_with(|| reach_through(&mut [edge.to].into_iter(), state));
                if intervals.is_empty() {
                    continue;
                }
                let restricted = intervals.intersect(self.rel_time[edge.rel as usize], FOREVER);
                if state.add(edge.rel, edge.from, &restricted) {
                    on_change(self.rel_crate[edge.rel as usize]);
                }
            }
        }
    }
}

struct State {
    /// For each release, the features which reach a match and when, sorted by
    /// feature id.
    reach: Vec<Vec<(FeatureId, Intervals)>>,
    /// Releases with nonempty `reach`.
    touched: Vec<Rel>,
}

impl State {
    fn get(&self, rel: Rel, feature: FeatureId) -> Option<&Intervals> {
        let features = &self.reach[rel as usize];
        let i = features.binary_search_by_key(&feature, |(f, _)| *f).ok()?;
        Some(&features[i].1)
    }

    /// Returns whether anything changed.
    fn add(&mut self, rel: Rel, feature: FeatureId, intervals: &Intervals) -> bool {
        if intervals.is_empty() {
            return false;
        }
        let features = &mut self.reach[rel as usize];
        if features.is_empty() {
            self.touched.push(rel);
        }
        match features.binary_search_by_key(&feature, |(f, _)| *f) {
            Ok(i) => features[i].1.union_with(intervals),
            Err(i) => {
                features.insert(i, (feature, intervals.clone()));
                true
            }
        }
    }
}

fn forms_transitive_edge(kind: DependencyKind) -> bool {
    match kind {
        DependencyKind::Normal | DependencyKind::Build => true,
        DependencyKind::Dev => false,
    }
}

/// Calls `f` for each run of releases sharing the same time, in order.
fn for_each_time_group(rels: &[Rel], rel_time: &[Time], mut f: impl FnMut(Time, &[Rel])) {
    let mut rest = rels;
    while let Some(&first) = rest.first() {
        let time = rel_time[first as usize];
        let len = rest
            .iter()
            .position(|&rel| rel_time[rel as usize] != time)
            .unwrap_or(rest.len());
        f(time, &rest[..len]);
        rest = &rest[len..];
    }
}

/// Tarjan's algorithm, iteratively. Returns, for each node, the index of its
/// strongly connected component in the order that components are completed,
/// which is a topological order in which every node comes after all nodes it
/// has edges to.
fn scc_ranks(graph: &Csr<Krate>) -> Vec<u32> {
    let n = graph.offsets.len() - 1;
    let mut index = vec![NONE; n];
    let mut lowlink = vec![0; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::new();
    let mut rank = vec![0; n];
    let mut next_index = 0;
    let mut next_rank = 0;
    let mut call_stack: Vec<(u32, u32)> = Vec::new();

    for root in 0..n as u32 {
        if index[root as usize] != NONE {
            continue;
        }
        index[root as usize] = next_index;
        lowlink[root as usize] = next_index;
        next_index += 1;
        stack.push(root);
        on_stack[root as usize] = true;
        call_stack.push((root, graph.offsets[root as usize]));

        while let Some(&mut (v, ref mut pos)) = call_stack.last_mut() {
            if *pos < graph.offsets[v as usize + 1] {
                let w = graph.values[*pos as usize];
                *pos += 1;
                if index[w as usize] == NONE {
                    index[w as usize] = next_index;
                    lowlink[w as usize] = next_index;
                    next_index += 1;
                    stack.push(w);
                    on_stack[w as usize] = true;
                    call_stack.push((w, graph.offsets[w as usize]));
                } else if on_stack[w as usize] {
                    lowlink[v as usize] = lowlink[v as usize].min(index[w as usize]);
                }
            } else {
                call_stack.pop();
                if let Some(&(u, _)) = call_stack.last() {
                    lowlink[u as usize] = lowlink[u as usize].min(lowlink[v as usize]);
                }
                if lowlink[v as usize] == index[v as usize] {
                    loop {
                        let w = stack.pop().unwrap();
                        on_stack[w as usize] = false;
                        rank[w as usize] = next_rank;
                        if w == v {
                            break;
                        }
                    }
                    next_rank += 1;
                }
            }
        }
    }
    rank
}
