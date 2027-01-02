//! Derived acceleration for exact Service dependency fan-out.
//!
//! Fiber-owned era-local [`DependencyEdge`](crate::fiber::DependencyEdge) rows are
//! authoritative. This index stores only the reverse projection needed to find
//! likely dependents cheaply. If the projection is unavailable or known
//! incomplete, callers fall back to scanning resident Fibers; index order,
//! allocation, and history never participate in diagnostics or target equality.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

use crate::context::RealmKey;
use crate::fiber::{Fiber, FiberId};

#[derive(Clone, PartialEq, Eq)]
struct OrderedFiberId(FiberId);

impl PartialOrd for OrderedFiberId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedFiberId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.sort_key().cmp(&other.0.sort_key())
    }
}

/// Optional reverse projection beside the authoritative Service store and
/// Fiber-owned exact edges. A missing/incomplete projection changes cost only.
pub(crate) struct DependencyIndex {
    state: Mutex<IndexState>,
}

struct IndexState {
    /// resolved edge → the fibers declaring it. Ordering is nonsemantic.
    reverse: HashMap<(String, RealmKey), BTreeMap<OrderedFiberId, Weak<Fiber>>>,
    /// Whether this projection is known complete. False means callers must scan authority.
    complete: bool,
}

impl Default for DependencyIndex {
    fn default() -> Self {
        Self {
            state: Mutex::new(IndexState {
                reverse: HashMap::new(),
                complete: true,
            }),
        }
    }
}

impl DependencyIndex {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Project a freshly spawned Fiber's authoritative exact edges into the
    /// reverse acceleration map. Called only from the spawn path.
    ///
    /// A fiber that is already dead here (typed group removal that won
    /// the attach-vs-dispose race between registry membership and this
    /// line) is skipped: its edges have no observer left to serve.
    pub(crate) fn register(&self, fiber: &Arc<Fiber>) {
        let id = OrderedFiberId(fiber.id().clone());
        let mut state = self.state.lock();
        if !state.complete {
            return;
        }
        // This check belongs inside the same critical section as insertion.
        // Disposal writes the death mark before taking this lock to unregister:
        // if registration owns the lock first, unregister follows and removes
        // its rows; if disposal owns/completes the ordering first, this check
        // refuses the late insertion. There is no unregister-before-register
        // third outcome that can resurrect a dead Fiber's derived reverse rows.
        if !fiber.is_alive() {
            return;
        }
        for edge in fiber.dependency_edges().iter() {
            state
                .reverse
                .entry((edge.service.clone(), edge.realm))
                .or_default()
                .insert(id.clone(), Arc::downgrade(fiber));
        }
    }

    /// Remove a Fiber from the derived reverse projection beside its death mark.
    /// Idempotent: an unknown ID
    /// (never registered,
    /// or a race-lost register after dispose) is a no-op.
    pub(crate) fn unregister(&self, fiber: &Fiber) {
        let id = OrderedFiberId(fiber.id().clone());
        let mut state = self.state.lock();
        for edge in fiber.dependency_edges().iter() {
            let key = (edge.service.clone(), edge.realm);
            if let Some(map) = state.reverse.get_mut(&key) {
                map.remove(&id);
                if map.is_empty() {
                    state.reverse.remove(&key);
                }
            }
        }
    }

    /// Replace the authoritative edges and their reverse projection while
    /// fan-out readers are excluded from the index.
    #[cfg(feature = "internal-api")]
    pub(crate) fn replace(&self, fiber: &Arc<Fiber>, next: Arc<[crate::fiber::DependencyEdge]>) {
        let id = OrderedFiberId(fiber.id().clone());
        let mut state = self.state.lock();
        let previous = fiber.swap_dependency_edges(next.clone());
        if !state.complete {
            return;
        }
        for edge in previous.iter() {
            let key = (edge.service.clone(), edge.realm);
            if let Some(map) = state.reverse.get_mut(&key) {
                map.remove(&id);
                if map.is_empty() {
                    state.reverse.remove(&key);
                }
            }
        }
        if fiber.is_alive() {
            for edge in next.iter() {
                state
                    .reverse
                    .entry((edge.service.clone(), edge.realm))
                    .or_default()
                    .insert(id.clone(), Arc::downgrade(fiber));
            }
        }
    }

    /// The unique dependents with upgradeable handles for any requested
    /// service edge (ADR 0024).
    ///
    /// The implementation returns a stable key-major order for determinism,
    /// but that order is acceleration detail and has no semantic meaning.
    /// Duplicate declarations, duplicate requested edges, and fibers matching
    /// several edges therefore produce one result. All edge lists are read and
    /// dead `Weak`s pruned under one lock, so the union is one atomic index
    /// snapshot rather than a caller-composed sequence of observations.
    pub(crate) fn dependents_of(&self, edges: &[(String, RealmKey)]) -> Option<Vec<Arc<Fiber>>> {
        // Every upgraded Arc leaves the critical section, including
        // duplicates. Dedup happens afterwards so dropping a redundant Arc
        // can never run Fiber (and therefore plugin/config) Drop under the
        // index lock (ADR 0010).
        let mut upgraded = Vec::new();
        {
            let mut state = self.state.lock();
            if !state.complete {
                return None;
            }
            let mut emptied = Vec::new();
            for edge in edges {
                let Some(map) = state.reverse.get_mut(edge) else {
                    continue;
                };
                let mut dead = Vec::new();
                for (id, weak) in map.iter() {
                    if let Some(fiber) = weak.upgrade() {
                        upgraded.push((id.0.clone(), fiber));
                    } else {
                        dead.push(id.clone());
                    }
                }
                for id in dead {
                    // A rejected entry contains only OrderedFiberId + Weak; its
                    // in-section drop cannot execute user code.
                    map.remove(&id);
                }
                if map.is_empty() {
                    emptied.push(edge.clone());
                }
            }
            for edge in emptied {
                // The dropped map contains no entries. Removing the map row
                // cannot execute user code inside the section.
                state.reverse.remove(&edge);
            }
        }

        let mut seen = HashSet::with_capacity(upgraded.len());
        let mut unique = Vec::with_capacity(upgraded.len());
        for (id, fiber) in upgraded {
            if seen.insert(id) {
                unique.push(fiber);
            }
        }
        Some(unique)
    }

    #[cfg(test)]
    pub(crate) fn disable_for_test(&self) {
        let mut state = self.state.lock();
        state.reverse.clear();
        state.complete = false;
    }

    #[cfg(test)]
    pub(crate) fn rebuild_for_test(&self, fibers: &[Arc<Fiber>]) {
        let mut reverse: HashMap<(String, RealmKey), BTreeMap<OrderedFiberId, Weak<Fiber>>> =
            HashMap::new();
        for fiber in fibers.iter().filter(|fiber| fiber.is_alive()) {
            let id = OrderedFiberId(fiber.id().clone());
            for edge in fiber.dependency_edges().iter() {
                reverse
                    .entry((edge.service.clone(), edge.realm))
                    .or_default()
                    .insert(id.clone(), Arc::downgrade(fiber));
            }
        }
        let mut state = self.state.lock();
        state.reverse = reverse;
        state.complete = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{Context, RealmKey};
    use crate::fiber::{DependencyEdge, Fiber};
    #[cfg(not(target_family = "wasm"))]
    use crate::test_harness as harness;

    fn fiber(name: &str, edges: &[(&str, RealmKey)]) -> Arc<Fiber> {
        Fiber::new_with_edges(
            name,
            edges
                .iter()
                .map(|(service, realm)| DependencyEdge::new((*service).to_owned(), *realm))
                .collect(),
        )
    }

    #[test]
    fn reverse_projection_matches_fiber_owned_edges_and_unregisters() {
        let index = DependencyIndex::new();
        let a = fiber("a", &[("svc", RealmKey::DEFAULT)]);
        let b = fiber("b", &[("other", RealmKey::DEFAULT)]);
        index.register(&a);
        index.register(&b);
        let edge = [("svc".to_owned(), RealmKey::DEFAULT)];
        assert_eq!(index.dependents_of(&edge).unwrap().len(), 1);
        index.unregister(&a);
        assert!(index.dependents_of(&edge).unwrap().is_empty());
        assert_eq!(
            a.dependency_edges()[0].service,
            "svc",
            "unregister never erases Fiber authority"
        );
    }

    #[test]
    fn clearing_and_rebuilding_projection_changes_no_authoritative_edges() {
        let ctx = Context::new();
        let a = fiber("a", &[("svc", RealmKey::DEFAULT)]);
        ctx.root.deps.register(&a);
        let edge = [("svc".to_owned(), RealmKey::DEFAULT)];
        assert_eq!(ctx.root.deps.dependents_of(&edge).unwrap().len(), 1);
        ctx.root.deps.disable_for_test();
        assert!(ctx.root.deps.dependents_of(&edge).is_none());
        assert_eq!(a.dependency_edges()[0].service, "svc");
        ctx.root.deps.rebuild_for_test(std::slice::from_ref(&a));
        assert_eq!(ctx.root.deps.dependents_of(&edge).unwrap().len(), 1);
    }

    #[test]
    fn dependent_set_deduplicates_without_defining_semantic_order() {
        let index = DependencyIndex::new();
        let overlap = fiber(
            "overlap",
            &[("alpha", RealmKey::DEFAULT), ("beta", RealmKey::DEFAULT)],
        );
        index.register(&overlap);
        let requested = [
            ("beta".to_owned(), RealmKey::DEFAULT),
            ("alpha".to_owned(), RealmKey::DEFAULT),
            ("beta".to_owned(), RealmKey::DEFAULT),
        ];
        let found = index.dependents_of(&requested).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id(), overlap.id());
    }

    crate::test_harness::cordis_test! {
    async fn late_registration_cannot_resurrect_a_dead_fiber() {
        let index = DependencyIndex::new();
        let fiber = fiber("dead", &[("svc", RealmKey::DEFAULT)]);
        fiber.dispose().await;
        index.register(&fiber);
        assert!(
            index
                .dependents_of(&[("svc".to_owned(), RealmKey::DEFAULT)])
                .unwrap()
                .is_empty()
        );
    }
    }

    #[test]
    fn dead_reverse_entries_are_pruned_lazily() {
        let index = DependencyIndex::new();
        let fiber = fiber("gone", &[("svc", RealmKey::DEFAULT)]);
        index.register(&fiber);
        drop(fiber);
        assert!(
            index
                .dependents_of(&[("svc".to_owned(), RealmKey::DEFAULT)])
                .unwrap()
                .is_empty()
        );
        assert!(index.state.lock().reverse.is_empty());
    }

    #[test]
    fn splitmix64_thousand_dependent_register_replace_unregister_parity_holds() {
        use crate::test_harness::SplitMix64;
        use std::collections::{BTreeMap, BTreeSet};

        let services = ["svc.a", "svc.b", "svc.c", "svc.d", "svc.e", "svc.f"];
        let index = DependencyIndex::new();
        let mut rng = SplitMix64::new(0xDE95_1024_2026_0035);

        let mut pool: Vec<(Arc<Fiber>, bool, Vec<usize>)> = Vec::with_capacity(1024);
        let mut model: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();

        for slot in 0..1024_usize {
            let deg = rng.next_range(3) + 1;
            let mut chosen = Vec::with_capacity(deg);
            for _ in 0..deg {
                let s = rng.next_range(services.len());
                if !chosen.contains(&s) {
                    chosen.push(s);
                }
            }
            let edge_specs: Vec<(&str, RealmKey)> = chosen
                .iter()
                .map(|&s| (services[s], RealmKey::DEFAULT))
                .collect();
            let f = fiber("dep-member", &edge_specs);
            index.register(&f);
            for &s in &chosen {
                model.entry(s).or_default().insert(slot);
            }
            pool.push((f, true, chosen));
        }

        for step in 0..600 {
            let slot = rng.next_range(pool.len());
            let action = rng.next_range(3);
            match action {
                0 if pool[slot].1 => {
                    index.unregister(&pool[slot].0);
                    for &s in &pool[slot].2 {
                        model.get_mut(&s).unwrap().remove(&slot);
                    }
                    pool[slot].1 = false;
                }
                0 => {
                    index.register(&pool[slot].0);
                    for &s in &pool[slot].2 {
                        model.entry(s).or_default().insert(slot);
                    }
                    pool[slot].1 = true;
                }
                #[cfg(feature = "internal-api")]
                1 if pool[slot].1 => {
                    let s_new = rng.next_range(services.len());
                    let next_edges: Arc<[DependencyEdge]> = vec![DependencyEdge::new(
                        services[s_new].to_owned(),
                        RealmKey::DEFAULT,
                    )]
                    .into();
                    index.replace(&pool[slot].0, next_edges);
                    for &old_s in &pool[slot].2 {
                        model.get_mut(&old_s).unwrap().remove(&slot);
                    }
                    model.entry(s_new).or_default().insert(slot);
                    pool[slot].2 = vec![s_new];
                }
                _ => {
                    if step % 25 == 0 {
                        let q = rng.next_range(services.len());
                        let query = [(services[q].to_owned(), RealmKey::DEFAULT)];
                        let actual: BTreeSet<(u64, usize)> = index
                            .dependents_of(&query)
                            .unwrap()
                            .into_iter()
                            .map(|f| f.id().sort_key())
                            .collect();
                        let expected: BTreeSet<(u64, usize)> = model
                            .get(&q)
                            .into_iter()
                            .flatten()
                            .map(|&idx| pool[idx].0.id().sort_key())
                            .collect();
                        assert_eq!(
                            actual, expected,
                            "step {step}: dependents mismatch for {}",
                            services[q]
                        );
                    }
                }
            }
        }

        for (slot, (f, registered, _)) in pool.iter().enumerate() {
            if *registered {
                index.unregister(f);
                for set in model.values_mut() {
                    set.remove(&slot);
                }
            }
        }
        assert!(
            OrderedFiberId(pool[0].0.id().clone()) < OrderedFiberId(pool[1].0.id().clone()),
            "OrderedFiberId PartialOrd must reflect monotonic FiberId creation sequence"
        );
        assert!(index.state.lock().reverse.is_empty());
    }
}
