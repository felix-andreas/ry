//! The collector against a model. A generator builds random object graphs, drops roots, stores
//! young objects into old ones and collects at random points; after every collection each object
//! the model still reaches must hold exactly what the model says. `FUZZ_ITERS` scales the budget.

use {
    heap::{
        Collection, ENVIRONMENT_BYTES, GcStress, Heap, HeapError, TRIPLE_BYTES,
        arena::Arena,
        object::{Sexp, SexpType, Slot, gp},
        records::{Fields, Layout},
        strings::Encoding,
    },
    std::collections::HashSet,
    syntax::testing::{SplitMix64, for_each_seed},
};

#[derive(Clone)]
enum Node {
    Integers(Vec<i32>),
    List(Vec<usize>),
    Char(Vec<u8>),
    Env(Vec<(usize, usize)>),
    /// A tuple whose slots hold live nodes or raw doubles.
    Record(Vec<Item>),
}

#[derive(Clone, Copy)]
enum Item {
    Child(usize),
    Raw(f64),
}

struct Model {
    nodes: Vec<Option<(Sexp, Node)>>,
    roots: Vec<usize>,
    symbols: Vec<Sexp>,
    strings: Vec<Vec<u8>>,
}

impl Model {
    fn live(&self) -> Vec<usize> {
        let mut seen = HashSet::new();
        let mut stack: Vec<usize> = self.roots.clone();
        while let Some(index) = stack.pop() {
            if !seen.insert(index) {
                continue;
            }
            match self.nodes[index].as_ref().map(|(_, node)| node) {
                Some(Node::List(children)) => stack.extend(children.iter().copied()),
                Some(Node::Env(bindings)) => stack.extend(bindings.iter().map(|(_, value)| *value)),
                Some(Node::Record(items)) => {
                    stack.extend(items.iter().filter_map(|item| match item {
                        Item::Child(child) => Some(*child),
                        Item::Raw(_) => None,
                    }))
                }
                _ => {}
            }
        }
        let mut live: Vec<usize> = seen.into_iter().collect();
        live.sort_unstable();
        live
    }
}

/// The handle stack is the model's root set: rebuilt from `roots` before each collection.
unsafe fn sync_roots(heap: &mut Heap, model: &Model) {
    heap.release_handles(0);
    for &root in &model.roots {
        if let Some((sexp, _)) = &model.nodes[root] {
            heap.root(*sexp);
        }
    }
}

unsafe fn verify(heap: &mut Heap, model: &mut Model) {
    // Interning every string ever made, dead or alive, must give a string with those bytes: a
    // dead entry left in the table would hand out a freed or reused slot.
    for bytes in model.strings.clone() {
        let interned = unsafe { heap.mk_char(&bytes, Encoding::Utf8).expect("interning") };
        unsafe {
            assert_eq!(
                interned.kind(),
                SexpType::Char,
                "the table kept a dead string"
            );
            assert_eq!(interned.bytes(), bytes.as_slice());
        }
    }
    let live: HashSet<usize> = model.live().into_iter().collect();
    for index in 0..model.nodes.len() {
        if !live.contains(&index) {
            model.nodes[index] = None;
        }
    }
    for index in &live {
        let (sexp, node) = model.nodes[*index].clone().expect("a live node");
        unsafe {
            match node {
                Node::Integers(values) => {
                    assert_eq!(sexp.kind(), SexpType::Integer, "node {index} changed type");
                    assert_eq!(
                        sexp.slice::<i32>(),
                        values.as_slice(),
                        "node {index} lost data"
                    );
                }
                Node::List(children) => {
                    assert_eq!(sexp.kind(), SexpType::List);
                    assert_eq!(sexp.length() as usize, children.len());
                    for (position, child) in children.iter().enumerate() {
                        let expected = model.nodes[*child].as_ref().expect("a live child").0;
                        assert_eq!(sexp.element(position), expected, "node {index}[{position}]");
                    }
                }
                Node::Char(bytes) => {
                    assert_eq!(sexp.kind(), SexpType::Char);
                    assert_eq!(sexp.bytes(), bytes.as_slice());
                    let again = heap.mk_char(&bytes, Encoding::Utf8).expect("interning");
                    assert_eq!(again, sexp, "a live string must stay interned");
                }
                Node::Env(bindings) => {
                    assert_eq!(sexp.kind(), SexpType::Environment);
                    for (symbol, value) in bindings {
                        let cell = heap.frame_cell(sexp, model.symbols[symbol]).expect("bound");
                        let expected = model.nodes[value].as_ref().expect("a live value").0;
                        assert_eq!(cell.cdr(), expected);
                    }
                }
                Node::Record(items) => {
                    assert_eq!(sexp.kind(), SexpType::Record, "node {index} changed type");
                    assert_eq!(sexp.record_slot_count(), items.len());
                    for (position, item) in items.iter().enumerate() {
                        let expected = match item {
                            Item::Child(child) => {
                                Slot::Handle(model.nodes[*child].as_ref().expect("a live child").0)
                            }
                            Item::Raw(value) => Slot::Real(*value),
                        };
                        assert_eq!(
                            sexp.record_slot(position),
                            expected,
                            "node {index}.{position}"
                        );
                    }
                }
            }
        }
    }
}

/// `verify` runs the barrier check before every minor collection and makes each reconcile prove
/// what it would free unreachable with a full collection instead of freeing it. Without it, a
/// reconcile frees for real, and the contents check after each collection catches a live vector
/// freed and reused.
fn run(seed: u64, steps: usize, stress: GcStress) {
    run_checked(seed, steps, stress, true);
}

fn run_checked(seed: u64, steps: usize, stress: GcStress, verify_reconcile: bool) {
    let mut rng = SplitMix64(seed);
    let mut heap = Heap::new();
    heap.update_policy(|policy| {
        policy.young_limit = 4096 + rng.below(64 * 1024);
        policy.young_large_limit = 4096 + rng.below(256 * 1024);
        // Checks the barrier, and that each header's old bit agrees with its mark, before
        // every minor collection.
        policy.verify = verify_reconcile;
        policy.stress = stress;
    });
    let mut model = Model {
        nodes: Vec::new(),
        roots: Vec::new(),
        symbols: Vec::new(),
        strings: Vec::new(),
    };
    unsafe {
        for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"] {
            model
                .symbols
                .push(heap.install(name.as_bytes()).expect("install"));
        }
        // Pretenured objects are built and stored into like young ones, and old ones point at
        // them, so the barrier check at each collection proves the flush remembered exactly
        // the pretenured parents of young children.
        let mut pretenuring = 0u32;
        let mut suspended = None;
        for _ in 0..steps {
            if rng.chance(1, 8) {
                match (rng.below(4), suspended) {
                    (_, Some(depth)) => {
                        heap.resume_pretenuring(depth);
                        suspended = None;
                    }
                    (0, None) if pretenuring > 0 => suspended = Some(heap.suspend_pretenuring()),
                    (1 | 2, None) if pretenuring < 2 => {
                        heap.begin_pretenuring();
                        pretenuring += 1;
                    }
                    (_, None) if pretenuring > 0 => {
                        heap.end_pretenuring();
                        pretenuring -= 1;
                    }
                    _ => {}
                }
            }
            let live = model.live();
            sync_roots(&mut heap, &model);
            // Without the extra handles, a live node the roots reach only through a counted
            // field is what a reconcile must leave alone.
            if verify_reconcile {
                for &index in &live {
                    heap.root(model.nodes[index].as_ref().expect("live").0);
                }
            }
            match rng.below(10) {
                0..=2 => {
                    // A reconcile frees large vectors only, and runs at a large allocation.
                    let large = if verify_reconcile { 10 } else { 2 };
                    let bound = if rng.chance(1, large) { 600 } else { 12 };
                    let length = rng.below(bound);
                    let values: Vec<i32> = (0..length).map(|_| rng.next_u64() as i32).collect();
                    let sexp = heap
                        .alloc_vector(SexpType::Integer, length as isize)
                        .expect("alloc");
                    sexp.slice_mut::<i32>().copy_from_slice(&values);
                    model.nodes.push(Some((sexp, Node::Integers(values))));
                    model.roots.push(model.nodes.len() - 1);
                }
                3 | 4 if !live.is_empty() => {
                    // A list past the small-object classes keeps cards, which the stores of
                    // step 6 then dirty at random positions.
                    let length = if rng.chance(1, 16) {
                        260 + rng.below(600)
                    } else {
                        rng.below(5)
                    };
                    let children: Vec<usize> =
                        (0..length).map(|_| live[rng.below(live.len())]).collect();
                    let sexp = heap
                        .alloc_vector(SexpType::List, children.len() as isize)
                        .expect("alloc");
                    for (position, child) in children.iter().enumerate() {
                        let child = model.nodes[*child].as_ref().expect("live").0;
                        heap.set_element(sexp, position, child);
                    }
                    // A list built from temporaries, as `list(id[keep], v[keep])` is, holds the
                    // only references to them.
                    if !verify_reconcile && rng.chance(1, 2) {
                        model.roots.retain(|root| !children.contains(root));
                    }
                    model.nodes.push(Some((sexp, Node::List(children))));
                    model.roots.push(model.nodes.len() - 1);
                }
                5 => {
                    let bytes: Vec<u8> = (0..rng.below(6))
                        .map(|_| b"abcxyz\xc3\xa9"[rng.below(8)])
                        .collect();
                    let sexp = heap.mk_char(&bytes, Encoding::Utf8).expect("mk_char");
                    if !model.strings.contains(&bytes) {
                        model.strings.push(bytes.clone());
                    }
                    let existing = live.iter().find(|index| {
                        matches!(&model.nodes[**index], Some((other, Node::Char(_))) if *other == sexp)
                    });
                    match existing {
                        Some(index) => model.roots.push(*index),
                        None => {
                            model.nodes.push(Some((sexp, Node::Char(bytes))));
                            model.roots.push(model.nodes.len() - 1);
                        }
                    }
                }
                6 if !live.is_empty() => {
                    // Store a fresh object into an existing, possibly old, list or environment.
                    let target = live[rng.below(live.len())];
                    let child = live[rng.below(live.len())];
                    let child_sexp = model.nodes[child].as_ref().expect("live").0;
                    let source = model.nodes[child].clone();
                    match model.nodes[target].clone() {
                        // Copy a run of another list's elements, as `Rf_duplicate` does.
                        Some((sexp, Node::List(mut children)))
                            if child != target
                                && rng.chance(1, 3)
                                && matches!(&source, Some((_, Node::List(from))) if !from.is_empty()) =>
                        {
                            let Some((from_sexp, Node::List(from))) = source else {
                                unreachable!("matched above")
                            };
                            let count = rng.below(children.len().min(from.len()) + 1);
                            let to_start = rng.below(children.len() - count + 1);
                            let from_start = rng.below(from.len() - count + 1);
                            heap.copy_elements(sexp, to_start, from_sexp, from_start, count);
                            children[to_start..to_start + count]
                                .copy_from_slice(&from[from_start..from_start + count]);
                            model.nodes[target] = Some((sexp, Node::List(children)));
                        }
                        Some((sexp, Node::List(mut children))) if !children.is_empty() => {
                            let position = rng.below(children.len());
                            heap.set_element(sexp, position, child_sexp);
                            children[position] = child;
                            model.nodes[target] = Some((sexp, Node::List(children)));
                        }
                        Some((sexp, Node::Env(mut bindings))) => {
                            let symbol = rng.below(model.symbols.len());
                            heap.define(sexp, model.symbols[symbol], child_sexp)
                                .expect("define");
                            bindings.retain(|(bound, _)| *bound != symbol);
                            bindings.push((symbol, child));
                            model.nodes[target] = Some((sexp, Node::Env(bindings)));
                        }
                        _ => {}
                    }
                }
                9 if !live.is_empty() && rng.chance(1, 2) => {
                    // A tuple, sometimes wider than the unboxed mask, mixing handles and raw
                    // doubles; the doubles are fresh scalars, rooted until the tuple holds them.
                    // A length-one integer child would be stored raw, so children skip those.
                    let boxed: Vec<usize> = live
                        .iter()
                        .copied()
                        .filter(|index| {
                            !matches!(&model.nodes[*index], Some((_, Node::Integers(values))) if values.len() == 1)
                        })
                        .collect();
                    let wide = !boxed.is_empty() && rng.chance(1, 8);
                    let width = if wide {
                        64 + rng.below(8)
                    } else {
                        rng.below(6)
                    };
                    let mut items = Vec::new();
                    let mut values = Vec::new();
                    for position in 0..width {
                        if position < 64 && (boxed.is_empty() || rng.chance(1, 2)) {
                            let value = (rng.next_u64() % 1000) as f64 / 8.0;
                            let scalar = heap.alloc_vector(SexpType::Real, 1).expect("alloc");
                            *(scalar.data() as *mut f64) = value;
                            heap.root(scalar);
                            items.push(Item::Raw(value));
                            values.push(scalar);
                        } else {
                            let child = boxed[rng.below(boxed.len())];
                            items.push(Item::Child(child));
                            values.push(model.nodes[child].as_ref().expect("live").0);
                        }
                    }
                    let layout = heap.layouts.intern(Layout {
                        tag: None,
                        fields: Fields::Positional(width as u32),
                    });
                    let sexp = heap.alloc_record(layout, &values).expect("alloc");
                    model.nodes.push(Some((sexp, Node::Record(items))));
                    model.roots.push(model.nodes.len() - 1);
                }
                7 => {
                    let nil = heap.nil();
                    let sexp = heap.alloc_environment(nil).expect("env");
                    model.nodes.push(Some((sexp, Node::Env(Vec::new()))));
                    model.roots.push(model.nodes.len() - 1);
                }
                8 if !model.roots.is_empty() => {
                    let drop = rng.below(model.roots.len());
                    model.roots.swap_remove(drop);
                }
                // Collections sweep what a reconcile would free, so the reconcile variant
                // collects less often.
                _ if !verify_reconcile && rng.chance(2, 3) => {}
                _ => {
                    sync_roots(&mut heap, &model);
                    let kind = match rng.below(4) {
                        0 => Collection::Major,
                        1 => Collection::Intermediate,
                        _ => Collection::Minor,
                    };
                    heap.collect(kind);
                    verify(&mut heap, &mut model);
                }
            }
        }
        if let Some(depth) = suspended {
            heap.resume_pretenuring(depth);
        }
        for _ in 0..pretenuring {
            heap.end_pretenuring();
        }
        sync_roots(&mut heap, &model);
        heap.collect(Collection::Minor);
        verify(&mut heap, &mut model);
        heap.collect(Collection::Major);
        verify(&mut heap, &mut model);
    }
}

#[test]
fn fuzz_object_graphs_survive_collection() {
    for_each_seed(40, |seed| run(seed, 400, GcStress::Off));
}

#[test]
fn fuzz_object_graphs_survive_stress_collection() {
    for_each_seed(8, |seed| run(1000 + seed, 150, GcStress::EveryAllocation));
}

#[test]
fn fuzz_object_graphs_survive_young_stress_collection() {
    for_each_seed(8, |seed| run(2000 + seed, 150, GcStress::Young));
}

#[test]
fn fuzz_reconciles_free_only_unreachable_vectors() {
    for_each_seed(40, |seed| run_checked(seed, 400, GcStress::Off, false));
}

#[test]
fn fuzz_reconciles_free_only_unreachable_vectors_under_stress() {
    for_each_seed(10, |seed| {
        run_checked(seed, 200, GcStress::EveryAllocation, false)
    });
}

#[test]
fn fuzz_reconciles_free_only_unreachable_vectors_under_young_stress() {
    for_each_seed(10, |seed| run_checked(seed, 200, GcStress::Young, false));
}

/// An object that survived collections while a root reached it, and is then held by a Rust
/// local alone, as an argument reference detached from its pool is: plain stress has promoted
/// it, so only a major collection could free it, while young stress frees it at the next
/// allocation, as a minor collection would free it outside stress before its first promotion.
#[test]
fn young_stress_frees_a_survivor_that_only_a_rust_local_holds() {
    for (stress, freed) in [(GcStress::EveryAllocation, false), (GcStress::Young, true)] {
        let mut heap = Heap::new();
        heap.update_policy(|policy| policy.stress = stress);
        unsafe {
            let pool = heap.alloc_vector(SexpType::List, 1).expect("alloc");
            heap.add_global_root(pool);
            let pooled = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            heap.set_element(pool, 0, pooled);
            for _ in 0..4 {
                heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            }
            heap.set_element(pool, 0, heap.nil());
            let before = heap.stats().objects_freed;
            // Another size class, so the allocation cannot take the freed slot back.
            heap.alloc_vector(SexpType::Real, 64).expect("alloc");
            // Stress quarantines and poisons every freed object, in any build.
            assert_eq!(pooled.is_poisoned(), freed, "{stress:?}");
            assert!(heap.stats().objects_freed > before, "{stress:?}");
        }
    }
}

/// A weak pair's value that is still young when a deeper collection traces the tenured list
/// holding it ages only to the younger old generation, so the list must stay remembered. If it
/// did not, the next intermediate collection would free the value without tracing the list,
/// leaving the pair pointing at a freed object (a bytecode inline cache's effect proof).
#[test]
fn deeper_collection_keeps_a_tenured_weak_pair_list_remembered() {
    for first in [Collection::Intermediate, Collection::Major] {
        let mut heap = Heap::new();
        unsafe {
            let key = heap.alloc_vector(SexpType::List, 0).expect("alloc");
            heap.add_global_root(key);
            let cache = heap.alloc_vector(SexpType::List, 2).expect("alloc");
            heap.add_global_root(cache);
            heap.mark_weak_pairs(cache);
            heap.collect(Collection::Major);
            heap.collect(Collection::Major);
            let mark = heap.handle_mark();
            let value = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            heap.root(value);
            heap.set_element(cache, 0, key);
            heap.set_element(cache, 1, value);
            heap.collect(first);
            heap.release_handles(mark);
            heap.collect(Collection::Intermediate);
            assert_eq!(cache.element(1), heap.nil(), "after {first:?}");
        }
    }
}

/// The same where the entry was tenured by age, and an explicit full collection makes it younger
/// than the list because only a handle holds it.
#[test]
fn a_full_collection_remembers_a_weak_pair_list_whose_entry_it_makes_younger() {
    let mut heap = Heap::new();
    unsafe {
        let cache = heap.alloc_vector(SexpType::List, 2).expect("alloc");
        heap.add_global_root(cache);
        heap.mark_weak_pairs(cache);
        let mark = heap.handle_mark();
        let value = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.root(value);
        heap.set_element(cache, 0, value);
        heap.set_element(cache, 1, value);
        heap.collect(Collection::Intermediate);
        heap.collect(Collection::Intermediate);
        heap.collect(Collection::Major);
        heap.release_handles(mark);
        heap.collect(Collection::Intermediate);
        assert_eq!(cache.element(0), heap.nil());
        assert_eq!(cache.element(1), heap.nil());
    }
}

/// Past the bytes a reconcile waits for, so one dead vector runs it.
const BIG: isize = 600_000;

/// A large vector, filled so a freed and reused one would show.
unsafe fn big_vector(heap: &mut Heap, fill: f64) -> Sexp {
    unsafe {
        let vector = heap.alloc_vector(SexpType::Real, BIG).expect("alloc");
        vector.slice_mut::<f64>().fill(fill);
        vector
    }
}

/// A list holding `vector` as its only counted reference, with the list rooted and `vector`
/// not, so dropping it from the list leaves it at count zero.
unsafe fn held_by_list(heap: &mut Heap, vector: Sexp) -> Sexp {
    unsafe {
        let list = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.add_global_root(list);
        heap.set_element(list, 0, vector);
        list
    }
}

#[derive(Clone)]
enum Held {
    Empty,
    Vector(Sexp, f64),
    /// A list of vectors stored into the holder, so its release cascades to them.
    Nested(Sexp, Vec<(Sexp, f64)>),
}

/// Temporaries the way R code makes them: fresh large vectors stored into rooted lists, shared
/// between slots, overwritten, nested in lists of their own and protected for a while. After
/// every step each slot must hold the vector it was given, intact, and over the run the
/// reconciles must have freed some, without any collection having to.
#[test]
fn fuzz_temporaries_are_freed_and_live_vectors_kept() {
    for_each_seed(20, |seed| {
        let mut rng = SplitMix64(seed);
        let mut heap = Heap::new();
        unsafe {
            if rng.chance(1, 4) {
                heap.update_policy(|policy| policy.stress = GcStress::EveryAllocation);
            }
            let nil = heap.nil();
            const HOLDERS: usize = 4;
            const SLOTS: usize = 4;
            let holders: Vec<Sexp> = (0..HOLDERS)
                .map(|_| {
                    let list = heap
                        .alloc_vector(SexpType::List, SLOTS as isize)
                        .expect("alloc");
                    heap.add_global_root(list);
                    list
                })
                .collect();
            let mut model = vec![vec![Held::Empty; SLOTS]; HOLDERS];
            let mut protected: Vec<(Sexp, f64)> = Vec::new();
            let fresh = |heap: &mut Heap, rng: &mut SplitMix64| {
                let length = 600 + rng.below(30_000) as isize;
                let fill = rng.below(1000) as f64;
                let vector = heap.alloc_vector(SexpType::Real, length).expect("alloc");
                vector.slice_mut::<f64>().fill(fill);
                (vector, fill)
            };
            for step in 0..300 {
                let holder = rng.below(HOLDERS);
                let slot = rng.below(SLOTS);
                let held = match rng.below(8) {
                    0..=2 => {
                        let (vector, fill) = fresh(&mut heap, &mut rng);
                        Held::Vector(vector, fill)
                    }
                    3 => model[rng.below(HOLDERS)][rng.below(SLOTS)].clone(),
                    4 => {
                        let mark = heap.handle_mark();
                        let count = 1 + rng.below(3);
                        let list = heap
                            .alloc_vector(SexpType::List, count as isize)
                            .expect("alloc");
                        heap.root(list);
                        let mut items = Vec::new();
                        for position in 0..count {
                            let (vector, fill) = fresh(&mut heap, &mut rng);
                            heap.set_element(list, position, vector);
                            items.push((vector, fill));
                        }
                        heap.release_handles(mark);
                        Held::Nested(list, items)
                    }
                    5 => {
                        if let Held::Vector(vector, fill) = model[holder][slot] {
                            heap.roots.protect.protect(vector).expect("protect");
                            protected.push((vector, fill));
                        }
                        continue;
                    }
                    6 if !protected.is_empty() => {
                        heap.roots.protect.unprotect(1).expect("unprotect");
                        protected.pop();
                        continue;
                    }
                    _ => Held::Empty,
                };
                let value = match &held {
                    Held::Empty => nil,
                    Held::Vector(vector, _) | Held::Nested(vector, _) => *vector,
                };
                heap.set_element(holders[holder], slot, value);
                model[holder][slot] = held;
                if rng.chance(1, 40) {
                    heap.collect(match rng.below(3) {
                        0 => Collection::Major,
                        1 => Collection::Intermediate,
                        _ => Collection::Minor,
                    });
                }
                let intact = |vector: Sexp, fill: f64| {
                    let values = vector.slice::<f64>();
                    values.first() == Some(&fill) && values.last() == Some(&fill)
                };
                for (holder, slots) in model.iter().enumerate() {
                    for (slot, held) in slots.iter().enumerate() {
                        let stored = holders[holder].element(slot);
                        match held {
                            Held::Empty => assert_eq!(stored, nil),
                            Held::Vector(vector, fill) => {
                                assert_eq!(stored, *vector, "seed {seed} step {step}");
                                assert!(intact(*vector, *fill), "seed {seed} step {step}");
                            }
                            Held::Nested(list, items) => {
                                assert_eq!(stored, *list, "seed {seed} step {step}");
                                for (position, (vector, fill)) in items.iter().enumerate() {
                                    assert_eq!(list.element(position), *vector);
                                    assert!(intact(*vector, *fill), "seed {seed} step {step}");
                                }
                            }
                        }
                    }
                }
                for &(vector, fill) in &protected {
                    assert!(
                        intact(vector, fill),
                        "seed {seed} step {step}: a protected vector"
                    );
                }
            }
            assert!(
                heap.stats().vectors_released > 0,
                "seed {seed}: nothing was released"
            );
        }
    });
}

#[test]
fn a_dropped_large_vector_is_freed_at_the_next_large_allocation() {
    let mut heap = Heap::new();
    unsafe {
        let mark = heap.handle_mark();
        let vector = big_vector(&mut heap, 1.5);
        heap.root(vector);
        let list = held_by_list(&mut heap, vector);
        heap.release_handles(mark);
        let nil = heap.nil();
        heap.set_element(list, 0, nil);
        big_vector(&mut heap, 2.5);
        let stats = heap.stats();
        assert_eq!(stats.vectors_released, 1);
        assert_eq!(stats.minor_collections + stats.major_collections, 0);
    }
}

/// `gc()`'s "max used" is the most vector cells live at once. A vector that survived a collection
/// and is then released apart from one must leave the live count, or a loop that makes and drops
/// one such vector per iteration reports the sum of all of them.
#[test]
fn released_old_vectors_leave_the_peak_at_one_vector() {
    let mut heap = Heap::new();
    unsafe {
        heap.collect(Collection::Major);
        heap.reset_max_usage();
        let baseline = heap.stats().live_vector_cells;
        let list = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.add_global_root(list);
        let nil = heap.nil();
        for round in 0..20 {
            let mark = heap.handle_mark();
            let vector = big_vector(&mut heap, round as f64);
            heap.root(vector);
            heap.set_element(list, 0, vector);
            heap.release_handles(mark);
            heap.collect(Collection::Minor);
            heap.set_element(list, 0, nil);
            // The next large allocation reconciles, which frees the dead old vector.
            big_vector(&mut heap, -1.0);
        }
        heap.collect(Collection::Minor);
        let one_vector = BIG as u64;
        let peak = heap.stats().max_vector_cells - baseline;
        assert!(heap.stats().vectors_released >= 19);
        assert!(
            peak < 3 * one_vector,
            "max used is {peak} cells, but at most two vectors of {one_vector} cells were live"
        );
    }
}

/// GNU R raises "max used" when it allocates, so a large vector made and dropped before any
/// collection runs still counts toward the peak.
#[test]
fn a_large_vector_dropped_before_a_collection_counts_toward_the_peak() {
    let mut heap = Heap::new();
    unsafe {
        heap.collect(Collection::Major);
        heap.reset_max_usage();
        let baseline = heap.stats().max_vector_cells;
        let mark = heap.handle_mark();
        big_vector(&mut heap, 1.0);
        heap.release_handles(mark);
        assert_eq!(heap.stats().minor_collections, 0);
        let peak = heap.stats().max_vector_cells - baseline;
        assert!(
            peak >= BIG as u64,
            "max used grew by {peak} cells, below the {BIG} cells of the vector"
        );
    }
}

#[test]
fn a_dead_list_gives_up_its_large_elements() {
    let mut heap = Heap::new();
    unsafe {
        let mark = heap.handle_mark();
        let inner = heap.alloc_vector(SexpType::List, 3).expect("alloc");
        heap.root(inner);
        for slot in 0..3 {
            let vector = big_vector(&mut heap, slot as f64);
            heap.set_element(inner, slot, vector);
        }
        let outer = held_by_list(&mut heap, inner);
        heap.release_handles(mark);
        let nil = heap.nil();
        heap.set_element(outer, 0, nil);
        big_vector(&mut heap, 9.0);
        assert_eq!(heap.stats().vectors_released, 3);
    }
}

#[test]
fn a_protected_vector_at_count_zero_is_kept_until_unprotected() {
    let mut heap = Heap::new();
    unsafe {
        let vector = big_vector(&mut heap, 1.5);
        heap.roots.protect.protect(vector).expect("protect");
        let list = held_by_list(&mut heap, vector);
        let nil = heap.nil();
        heap.set_element(list, 0, nil);
        big_vector(&mut heap, 2.5);
        assert_eq!(heap.stats().vectors_released, 0);
        assert!(vector.slice::<f64>().iter().all(|value| *value == 1.5));
        // Unprotecting stores nothing, so the vector waits for the next reconcile, which the
        // next dead vector runs.
        heap.roots.protect.unprotect(1).expect("unprotect");
        let mark = heap.handle_mark();
        let other = big_vector(&mut heap, 3.5);
        heap.root(other);
        heap.set_element(list, 0, other);
        heap.release_handles(mark);
        heap.set_element(list, 0, nil);
        big_vector(&mut heap, 4.5);
        assert_eq!(heap.stats().vectors_released, 2);
    }
}

/// Fields of an untracked cell (`DISABLE_REFCNT`) do not count, so the cell is a root for the
/// reconcile.
#[test]
fn an_untracked_holder_keeps_a_vector_at_count_zero() {
    let mut heap = Heap::new();
    unsafe {
        let nil = heap.nil();
        let cell = heap.cons(nil, nil).expect("cons");
        heap.add_global_root(cell);
        heap.untrack_references(cell);
        let mark = heap.handle_mark();
        let vector = big_vector(&mut heap, 1.5);
        heap.root(vector);
        heap.set_car(cell, vector);
        let list = held_by_list(&mut heap, vector);
        heap.release_handles(mark);
        heap.set_element(list, 0, nil);
        big_vector(&mut heap, 2.5);
        heap.collect(Collection::Minor);
        assert_eq!(heap.stats().vectors_released, 0);
        assert!(cell.car().slice::<f64>().iter().all(|value| *value == 1.5));
    }
}

/// Native code storing through an escaped list's element pointer counts nothing, so the escaped
/// list's elements are roots until the escape retires and recounts them.
#[test]
fn an_escaped_list_keeps_what_native_code_stored_into_it() {
    let mut heap = Heap::new();
    unsafe {
        let escaped = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.add_global_root(escaped);
        heap.escape(escaped, true);
        let mark = heap.handle_mark();
        let vector = big_vector(&mut heap, 1.5);
        heap.root(vector);
        *escaped
            .slice_mut::<Sexp>()
            .first_mut()
            .expect("one element") = vector;
        let list = held_by_list(&mut heap, vector);
        heap.release_handles(mark);
        let nil = heap.nil();
        heap.set_element(list, 0, nil);
        big_vector(&mut heap, 2.5);
        assert_eq!(heap.stats().vectors_released, 0);
        heap.retire_escaped();
        assert_eq!(vector.refcount(), 1);
        heap.set_element(escaped, 0, nil);
        big_vector(&mut heap, 3.5);
        assert_eq!(heap.stats().vectors_released, 1);
    }
}

#[test]
fn pretenured_objects_are_old_and_keep_the_young_objects_they_hold() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        heap.collect(Collection::Minor);
        let young = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        *young.slice_mut::<i32>().first_mut().expect("one element") = 7;
        heap.root(young);
        heap.begin_pretenuring();
        // Built by unbarriered stores, as a reader fills what it allocates.
        let holder = heap.alloc_vector(SexpType::List, 2).expect("alloc");
        let inner = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.set_element(inner, 0, young);
        heap.set_element(holder, 0, inner);
        let suspended = heap.suspend_pretenuring();
        let fresh = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        *fresh.slice_mut::<i32>().first_mut().expect("one element") = 8;
        heap.resume_pretenuring(suspended);
        heap.set_element(holder, 1, fresh);
        heap.end_pretenuring();
        heap.add_global_root(holder);
        let collections = heap.stats().minor_collections;
        heap.collect(Collection::Minor);
        assert_eq!(heap.stats().minor_collections, collections + 1);
        heap.collect(Collection::Minor);
        heap.collect(Collection::Intermediate);
        heap.collect(Collection::Minor);
        assert_eq!(holder.element(0).element(0).slice::<i32>(), &[7]);
        assert_eq!(holder.element(1).slice::<i32>(), &[8]);
    }
}

#[test]
fn a_tenured_object_keeps_the_younger_old_objects_stored_into_it() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let tenured = heap.alloc_vector(SexpType::List, 2).expect("alloc");
        heap.root(tenured);
        heap.collect(Collection::Major);
        // Stored while young: a minor collection promotes the child only to the younger old
        // generation, so the tenured parent must stay remembered for the intermediate one.
        let first = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        *first.slice_mut::<i32>().first_mut().expect("one element") = 1;
        heap.set_element(tenured, 0, first);
        heap.collect(Collection::Minor);
        // Stored while old but untenured, after its only other holder let go of it.
        let holder = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.root(holder);
        let second = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        *second.slice_mut::<i32>().first_mut().expect("one element") = 2;
        heap.set_element(holder, 0, second);
        heap.collect(Collection::Minor);
        heap.set_element(tenured, 1, second);
        heap.set_element(holder, 0, heap.nil());
        heap.collect(Collection::Intermediate);
        assert_eq!(tenured.element(0).slice::<i32>(), &[1]);
        assert_eq!(tenured.element(1).slice::<i32>(), &[2]);
        heap.collect(Collection::Minor);
        heap.collect(Collection::Major);
        assert_eq!(tenured.element(1).slice::<i32>(), &[2]);
        assert_eq!(heap.stats().intermediate_collections, 1);
    }
}

#[test]
fn a_large_list_keeps_young_objects_stored_into_any_card() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let list = heap.alloc_vector(SexpType::List, 100_000).expect("alloc");
        heap.preserve(list);
        heap.collect(Collection::Major);
        heap.collect(Collection::Major);
        let positions = [0, 127, 128, 50_000, 99_999];
        for round in 0..3 {
            for &position in &positions {
                let young = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
                *young.slice_mut::<i32>().first_mut().expect("one element") =
                    (position + round) as i32;
                heap.set_element(list, position, young);
            }
            let source = heap.alloc_vector(SexpType::List, 300).expect("alloc");
            heap.root(source);
            for index in 0..300 {
                let young = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
                *young.slice_mut::<i32>().first_mut().expect("one element") = index as i32;
                heap.set_element(source, index, young);
            }
            heap.copy_elements(list, 70_000, source, 0, 300);
            heap.collect(Collection::Minor);
            heap.collect(Collection::Minor);
            heap.collect(if round == 1 {
                Collection::Major
            } else {
                Collection::Intermediate
            });
            for &position in &positions {
                assert_eq!(
                    list.element(position).slice::<i32>(),
                    &[(position + round) as i32]
                );
            }
            assert_eq!(list.element(70_299).slice::<i32>(), &[299]);
        }
    }
}

/// A deeper collection marks a repeated string in a tenured character vector once, so the
/// card of every later copy must still learn that the string is younger than the vector.
#[test]
fn a_string_repeated_across_cards_keeps_each_card_dirty() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let strings = heap.alloc_vector(SexpType::String, 1_000).expect("alloc");
        heap.preserve(strings);
        heap.collect(Collection::Major);
        heap.collect(Collection::Major);
        let repeated = heap
            .mk_char(b"repeated string", Encoding::Utf8)
            .expect("mk_char");
        heap.set_element(strings, 0, repeated);
        heap.set_element(strings, 500, repeated);
        heap.collect(Collection::Major);
        let other = heap.mk_char(b"other", Encoding::Utf8).expect("mk_char");
        heap.set_element(strings, 0, other);
        heap.collect(Collection::Minor);
        heap.collect(Collection::Intermediate);
        heap.collect(Collection::Minor);
        assert_eq!(strings.element(500).slice::<u8>(), b"repeated string");
        assert_eq!(
            heap.mk_char(b"repeated string", Encoding::Utf8),
            Ok(strings.element(500))
        );
    }
}

#[test]
fn a_vector_of_distinct_strings_keeps_a_later_card_dirty() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let strings = heap.alloc_vector(SexpType::String, 1_000).expect("alloc");
        heap.preserve(strings);
        for index in 0..1_000 {
            let string = heap
                .mk_char(format!("distinct {index}").as_bytes(), Encoding::Utf8)
                .expect("mk_char");
            heap.set_element(strings, index, string);
        }
        heap.collect(Collection::Major);
        heap.collect(Collection::Major);
        let young = heap.mk_char(b"young", Encoding::Utf8).expect("mk_char");
        heap.set_element(strings, 900, young);
        heap.collect(Collection::Major);
        heap.collect(Collection::Minor);
        heap.collect(Collection::Intermediate);
        heap.collect(Collection::Minor);
        assert_eq!(strings.element(900).slice::<u8>(), b"young");
        assert_eq!(strings.element(5).slice::<u8>(), b"distinct 5");
    }
}

#[test]
fn a_frame_filled_across_minor_collections_keeps_every_young_binding() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let global = heap.known().global_env;
        let env = heap.alloc_environment(global).expect("alloc");
        heap.preserve(env);
        let symbol = |heap: &mut Heap, index: usize| {
            heap.install(format!("f{index}").as_bytes())
                .expect("install")
        };
        let define = |heap: &mut Heap, index: usize, value: i32| {
            let name = symbol(heap, index);
            let young = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            *young.slice_mut::<i32>().first_mut().expect("one element") = value;
            heap.define(env, name, young).expect("define");
        };
        for index in 0..40 {
            define(&mut heap, index, index as i32);
        }
        heap.collect(Collection::Major);
        heap.collect(Collection::Major);
        // Each round appends young bindings to the tenured frame and redefines an old one, and a
        // minor collection rescans only the slots appended since the last.
        for round in 0..4 {
            for index in 40 + round * 30..70 + round * 30 {
                define(&mut heap, index, index as i32);
            }
            heap.collect(Collection::Minor);
            define(&mut heap, round, 1000 + round as i32);
            heap.collect(Collection::Minor);
        }
        // Removing most bindings compacts the remembered frame, which moves young cells into
        // slots a minor collection had already scanned.
        for index in (0..160).filter(|index| index % 3 != 0) {
            let name = symbol(&mut heap, index);
            assert_eq!(heap.remove_binding(env, name), Ok(true));
        }
        for index in 160..200 {
            define(&mut heap, index, index as i32);
        }
        heap.collect(Collection::Minor);
        heap.collect(Collection::Minor);
        heap.collect(Collection::Intermediate);
        heap.collect(Collection::Minor);
        for index in (0..200).filter(|index| *index >= 160 || index % 3 == 0) {
            let name = symbol(&mut heap, index);
            let expected = if index < 4 {
                1000 + index as i32
            } else {
                index as i32
            };
            assert_eq!(
                heap.frame_cell(env, name)
                    .expect("bound")
                    .cdr()
                    .slice::<i32>(),
                &[expected]
            );
        }
    }
}

#[test]
fn moved_elements_keep_their_counts_and_survive_in_the_new_vector() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let from = heap.alloc_vector(SexpType::List, 400).expect("alloc");
        heap.preserve(from);
        heap.collect(Collection::Major);
        heap.collect(Collection::Major);
        for index in 0..400 {
            let young = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            *young.slice_mut::<i32>().first_mut().expect("one element") = index as i32;
            heap.set_element(from, index, young);
        }
        let counts: Vec<_> = (0..400)
            .map(|index| from.element(index).refcount())
            .collect();
        let to = heap.alloc_vector(SexpType::List, 500).expect("alloc");
        heap.root(to);
        heap.move_elements(to, from);
        assert_eq!(from.length(), 0);
        heap.collect(Collection::Minor);
        heap.collect(Collection::Intermediate);
        heap.collect(Collection::Major);
        for (index, &count) in counts.iter().enumerate() {
            assert_eq!(to.element(index).slice::<i32>(), &[index as i32]);
            assert_eq!(to.element(index).refcount(), count);
        }
    }
}

#[test]
fn an_intermediate_collection_frees_promoted_garbage_but_not_tenured_garbage() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let holder = heap.alloc_vector(SexpType::List, 2).expect("alloc");
        heap.preserve(holder);
        let tenured = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.set_element(holder, 0, tenured);
        // Each collection ages a survivor that a lasting root reaches by one generation, so
        // tenuring takes two.
        heap.collect(Collection::Major);
        heap.collect(Collection::Major);
        let promoted = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.set_element(holder, 1, promoted);
        heap.collect(Collection::Minor);
        heap.set_element(holder, 0, heap.nil());
        heap.set_element(holder, 1, heap.nil());
        let before = heap.stats().objects_freed;
        heap.collect(Collection::Intermediate);
        assert_eq!(heap.stats().objects_freed, before + 1);
        // Verification quarantines and poisons every freed object, in any build.
        assert!(promoted.is_poisoned());
        assert_eq!(tenured.kind(), SexpType::Integer);
        heap.collect(Collection::Major);
        assert_eq!(heap.stats().objects_freed, before + 2);
    }
}

#[test]
fn a_major_collection_ages_a_young_survivor_only_to_the_younger_old_generation() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let parent = heap.alloc_vector(SexpType::List, 2).expect("alloc");
        heap.preserve(parent);
        heap.collect(Collection::Major);
        heap.collect(Collection::Major);
        // Temporaries still in use when a major collection runs, held by a tenured parent.
        for index in 0..2 {
            let temporary = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            *temporary
                .slice_mut::<i32>()
                .first_mut()
                .expect("one element") = index as i32;
            heap.set_element(parent, index, temporary);
        }
        // Verifying this repeated collection would run another, which ages them once more.
        heap.update_policy(|policy| policy.verify = false);
        heap.collect(Collection::Major);
        heap.update_policy(|policy| policy.verify = true);
        // One dies, and an intermediate collection frees it without waiting for a major one.
        // The other must survive, so the major collection left the parent remembered.
        heap.set_element(parent, 0, heap.nil());
        let before = heap.stats().objects_freed;
        heap.collect(Collection::Intermediate);
        assert_eq!(heap.stats().objects_freed, before + 1);
        assert_eq!(parent.element(1).slice::<i32>(), &[1]);
    }
}

#[test]
fn stores_through_an_escaped_pointer_survive_minor_collections() {
    let mut heap = Heap::new();
    unsafe {
        let strings = heap.alloc_vector(SexpType::String, 2).expect("alloc");
        let list = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.root(strings);
        heap.root(list);
        heap.collect(Collection::Minor);
        heap.escape(strings, true);
        heap.escape(list, true);
        // Native code stores through the raw element pointers, bypassing the barrier.
        let text = heap
            .mk_char(b"escaped text", Encoding::Native)
            .expect("mk_char");
        *strings
            .slice_mut::<Sexp>()
            .first_mut()
            .expect("two elements") = text;
        let young = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        *young.slice_mut::<i32>().first_mut().expect("one element") = 7;
        *list.slice_mut::<Sexp>().first_mut().expect("one element") = young;
        heap.collect(Collection::Minor);
        assert_eq!(strings.element(0).bytes(), b"escaped text");
        assert_eq!(list.element(0).slice::<i32>(), &[7]);

        // The call returns: the stores made before it are caught once more, then the vectors
        // are ordinary objects again.
        let later = heap
            .mk_char(b"stored before return", Encoding::Native)
            .expect("mk_char");
        *strings
            .slice_mut::<Sexp>()
            .get_mut(1)
            .expect("two elements") = later;
        heap.retire_escaped();
        heap.collect(Collection::Minor);
        assert_eq!(strings.element(1).bytes(), b"stored before return");
        heap.collect(Collection::Major);
        assert_eq!(strings.element(0).bytes(), b"escaped text");
        assert_eq!(strings.element(1).bytes(), b"stored before return");
        assert_eq!(list.element(0).slice::<i32>(), &[7]);
    }
}

/// Native code permutes a large list and stores into it through element pointers, read-only and
/// writable, as data.table's `setcolorder` permutes columns through `DATAPTR_RO`, while
/// collections of every kind run at random points, some during the escape. The barrier check
/// runs before each collection short of a major one, and every element must hold what the model
/// says. The list spans several 128-element cards, so a permutation moves young elements between
/// dirty and clean cards. Whenever no escape is pending, each element's reference count must equal
/// the number of slots holding it, in the list and in a second list that never escapes, because a
/// barriered store into an escaped list must not be counted again when the escape retires.
#[test]
fn element_pointer_permutations_keep_the_write_barrier() {
    for_each_seed(200, |seed| {
        let mut rng = SplitMix64(0xca7d_5eed ^ seed);
        let mut heap = Heap::new();
        heap.update_policy(|policy| policy.verify = true);
        unsafe {
            let length = 129 + rng.below(600);
            let list = heap
                .alloc_vector(SexpType::List, length as isize)
                .expect("alloc");
            heap.add_global_root(list);
            let holder = heap.alloc_vector(SexpType::List, 16).expect("alloc");
            heap.add_global_root(holder);
            // A list that is still young when it escapes takes the other retirement path.
            if rng.chance(3, 4) {
                heap.collect(Collection::Major);
            }
            let mut model: Vec<Option<i32>> = vec![None; length];
            let mut next = 0;
            // Whether the list is escaped, and whether any pointer to it was writable.
            let mut escaped: Option<bool> = None;
            // Whether native code stored a duplicate through a read-only pointer, after which
            // counts may only err high.
            let mut overcounted = false;
            let mut young_integer = |heap: &mut Heap| {
                next += 1;
                let value = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
                *value.slice_mut::<i32>().first_mut().expect("one element") = next;
                (value, next)
            };
            for step in 0..80 {
                match rng.below(11) {
                    0 | 1 => {
                        let index = rng.below(length);
                        let (value, number) = young_integer(&mut heap);
                        heap.set_element(list, index, value);
                        model[index] = Some(number);
                        if rng.chance(1, 3) {
                            heap.set_element(holder, rng.below(16), value);
                        }
                    }
                    2 => {
                        let writable = rng.chance(1, 3);
                        heap.escape(list, writable);
                        escaped = Some(escaped.unwrap_or(false) || writable);
                    }
                    3 | 4 if escaped.is_some() => {
                        let elements = list.slice_mut::<Sexp>();
                        let start = rng.below(length);
                        let end = start + rng.below(length - start) + 1;
                        if rng.chance(1, 2) {
                            elements[start..end].reverse();
                            model[start..end].reverse();
                        } else {
                            let other = rng.below(length);
                            elements.swap(start, other);
                            model.swap(start, other);
                        }
                    }
                    5 if escaped == Some(true) => {
                        let index = rng.below(length);
                        let (value, number) = young_integer(&mut heap);
                        list.slice_mut::<Sexp>()[index] = value;
                        model[index] = Some(number);
                    }
                    6 => {
                        heap.retire_escaped();
                        escaped = None;
                    }
                    7 => {
                        let (value, _) = young_integer(&mut heap);
                        heap.set_attrib(list, value);
                    }
                    8 if escaped.is_some() => {
                        let from = rng.below(length);
                        let to = rng.below(length);
                        let elements = list.slice_mut::<Sexp>();
                        elements[to] = elements[from];
                        model[to] = model[from];
                        overcounted |= escaped == Some(false);
                    }
                    _ => {
                        let kind = match rng.below(8) {
                            0 => Collection::Major,
                            1 | 2 => Collection::Intermediate,
                            _ => Collection::Minor,
                        };
                        heap.collect(kind);
                        for (index, expected) in model.iter().enumerate() {
                            let element = list.element(index);
                            let found = (element.kind() == SexpType::Integer)
                                .then(|| element.slice::<i32>()[0]);
                            assert_eq!(
                                found, *expected,
                                "seed {seed}, step {step}: element {index} after a {kind:?} collection"
                            );
                        }
                    }
                }
                if escaped.is_none() {
                    let slots: Vec<Sexp> = list
                        .slice::<Sexp>()
                        .iter()
                        .chain(holder.slice::<Sexp>())
                        .chain(std::iter::once(&list.attrib()))
                        .copied()
                        .filter(|element| element.kind() == SexpType::Integer)
                        .collect();
                    for &element in &slots {
                        let holding = slots.iter().filter(|&&other| other == element).count();
                        let count = element.refcount() as usize;
                        assert!(
                            count == holding || overcounted && count > holding,
                            "seed {seed}, step {step}: an element {holding} slots hold counts {count}"
                        );
                    }
                }
            }
        }
    });
}

/// The ways a list can stop being what its escape's entry describes before the escape retires:
/// its contents move to another list, or the list dies.
#[test]
fn lists_that_change_hands_during_an_escape_keep_their_counts() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let nil = heap.known().nil;
        let element = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        let list = heap.alloc_vector(SexpType::List, 2).expect("alloc");
        heap.root(list);
        heap.set_element(list, 0, element);
        heap.escape(list, true);
        let grown = heap.alloc_vector(SexpType::List, 4).expect("alloc");
        heap.root(grown);
        heap.move_elements(grown, list);
        heap.retire_escaped();
        assert_eq!(grown.element(0), element);
        assert_eq!(
            element.refcount(),
            2,
            "a list whose pointer escaped is copied, so both lists count the element"
        );
        heap.release_handles(0);

        let holder = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.root(holder);
        let counted = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        let stored = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.root(stored);
        let dying = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.set_element(holder, 0, dying);
        heap.set_element(dying, 0, counted);
        heap.escape(dying, true);
        dying.slice_mut::<Sexp>()[0] = stored;
        heap.set_element(holder, 0, nil);
        heap.collect(Collection::Major);
        assert_eq!(
            counted.refcount(),
            0,
            "the list that died released what its snapshot counted"
        );
        assert_eq!(
            stored.refcount(),
            0,
            "and not what native code stored into it uncounted"
        );
        heap.retire_escaped();
    }
}

/// Counted changes to a list while native code holds a pointer to its elements, after native
/// code stored through that pointer uncounted. The counts may err high, never low: a value
/// another list holds must keep a count.
#[test]
fn counted_changes_during_an_escape_never_lose_a_count() {
    unsafe fn setup(heap: &mut Heap, length: isize) -> (Sexp, Sexp) {
        unsafe {
            let list = heap.alloc_vector(SexpType::List, length).expect("alloc");
            heap.add_global_root(list);
            heap.mark_resizable(list);
            let other = heap.alloc_vector(SexpType::List, 1).expect("alloc");
            heap.add_global_root(other);
            (list, other)
        }
    }
    unsafe fn integer(heap: &mut Heap) -> Sexp {
        unsafe { heap.alloc_vector(SexpType::Integer, 1).expect("alloc") }
    }
    unsafe {
        // A shift through a read-only pointer duplicates a value, then counted stores overwrite
        // both copies.
        let mut heap = Heap::new();
        let nil = heap.known().nil;
        let (list, other) = setup(&mut heap, 2);
        let (shared, alone) = (integer(&mut heap), integer(&mut heap));
        heap.set_element(list, 0, shared);
        heap.set_element(list, 1, alone);
        heap.set_element(other, 0, shared);
        heap.escape(list, false);
        list.slice_mut::<Sexp>()[1] = shared;
        heap.set_element(list, 0, nil);
        heap.set_element(list, 1, nil);
        assert!(shared.refcount() >= 1, "during the escape");
        heap.retire_escaped();
        assert!(
            shared.refcount() >= 1,
            "another list holds the duplicated value"
        );

        // A value from another list stored through a read-only pointer, then overwritten.
        let mut heap = Heap::new();
        let nil = heap.known().nil;
        let (list, other) = setup(&mut heap, 1);
        let (held, foreign) = (integer(&mut heap), integer(&mut heap));
        heap.set_element(list, 0, held);
        heap.set_element(other, 0, foreign);
        heap.escape(list, false);
        list.slice_mut::<Sexp>()[0] = foreign;
        heap.set_element(list, 0, nil);
        assert!(foreign.refcount() >= 1, "during the escape");
        heap.retire_escaped();
        assert!(
            foreign.refcount() >= 1,
            "another list holds the foreign value"
        );

        // A shrink drops a slot behind a writable pointer.
        let mut heap = Heap::new();
        let (list, other) = setup(&mut heap, 2);
        let (kept, dropped) = (integer(&mut heap), integer(&mut heap));
        heap.set_element(list, 0, kept);
        heap.set_element(list, 1, dropped);
        heap.set_element(other, 0, dropped);
        heap.escape(list, true);
        heap.resize_vector(list, 1).expect("shrink");
        heap.retire_escaped();
        assert_eq!((kept.refcount(), dropped.refcount()), (1, 1));

        // A grow and a counted store behind a read-only pointer change nothing native code did.
        let mut heap = Heap::new();
        let (list, _) = setup(&mut heap, 4);
        heap.resize_vector(list, 2).expect("shrink");
        let values = [integer(&mut heap), integer(&mut heap), integer(&mut heap)];
        heap.set_element(list, 0, values[0]);
        heap.set_element(list, 1, values[1]);
        heap.escape(list, false);
        heap.resize_vector(list, 3).expect("grow");
        heap.set_element(list, 2, values[2]);
        heap.retire_escaped();
        assert_eq!(
            values.map(|value| value.refcount()),
            [1, 1, 1],
            "exact counts"
        );
    }
}

#[test]
fn strings_are_interned_per_encoding_and_ascii_is_unmarked() {
    let mut heap = Heap::new();
    unsafe {
        let native = heap.mk_char(b"abc", Encoding::Native).expect("mk_char");
        let utf8 = heap.mk_char(b"abc", Encoding::Utf8).expect("mk_char");
        assert_eq!(native, utf8, "ASCII text is one object in every encoding");
        let e_utf8 = heap
            .mk_char("é".as_bytes(), Encoding::Utf8)
            .expect("mk_char");
        let e_bytes = heap
            .mk_char("é".as_bytes(), Encoding::Bytes)
            .expect("mk_char");
        assert_ne!(e_utf8, e_bytes);
        assert_eq!(Encoding::of(e_utf8), Encoding::Utf8);
        assert_eq!(Encoding::of(native), Encoding::Native);
        let na = heap.mk_char(b"NA", Encoding::Native).expect("NA");
        assert_ne!(heap.known().na_string, na);
        assert_eq!(
            heap.mk_char(b"a\0b", Encoding::Native),
            Err(HeapError::EmbeddedNul {
                bytes: b"a\0b".to_vec(),
                encoding: Encoding::Native,
            })
        );
        for bytes in [&b"0123\x00567abcdefgh"[..], b"abcdefgh01234\0"] {
            assert!(
                matches!(
                    heap.mk_char(bytes, Encoding::Native),
                    Err(HeapError::EmbeddedNul { .. })
                ),
                "a NUL inside a word or in the tail is found"
            );
        }
        let long_ascii = heap
            .mk_char(b"abcdefgh\x01\x7f", Encoding::Utf8)
            .expect("mk_char");
        assert!(long_ascii.has_gp(gp::ASCII));
        let high = heap
            .mk_char(b"\x80\x01\xff\x01abcdefgh", Encoding::Latin1)
            .expect("high bytes next to 0x01 are not NUL");
        assert_eq!(Encoding::of(high), Encoding::Latin1);
        let count = heap.string_count();
        heap.collect(Collection::Major);
        assert!(
            heap.string_count() < count,
            "unreferenced strings leave the table"
        );
    }
}

/// The scan that hashes a string also finds its NUL and non-ASCII bytes, reading words that end at
/// the last byte and may overlap. Every length up to several words and every byte position must
/// still be seen, and equal bytes must still meet in the table.
#[test]
fn every_byte_position_is_scanned_at_every_length() {
    let mut heap = Heap::new();
    unsafe {
        heap.inhibit_collection();
        for length in 1..=48usize {
            let text: Vec<u8> = (0..length).map(|index| b'a' + (index % 26) as u8).collect();
            let first = heap.mk_char(&text, Encoding::Utf8).expect("mk_char");
            assert!(first.has_gp(gp::ASCII), "length {length} is ASCII");
            assert_eq!(first.bytes(), &text[..]);
            let copy = text.clone();
            let again = heap.mk_char(&copy, Encoding::Latin1).expect("mk_char");
            assert_eq!(first, again, "length {length} interns once");
            for position in 0..length {
                let mut with_nul = text.clone();
                with_nul[position] = 0;
                assert!(
                    matches!(
                        heap.mk_char(&with_nul, Encoding::Native),
                        Err(HeapError::EmbeddedNul { .. })
                    ),
                    "a NUL at {position} of {length} is found"
                );
                let mut high = text.clone();
                high[position] = 0xE9;
                let latin1 = heap.mk_char(&high, Encoding::Latin1).expect("mk_char");
                assert_eq!(
                    Encoding::of(latin1),
                    Encoding::Latin1,
                    "a high byte at {position} of {length} is not ASCII"
                );
                assert_ne!(latin1, first, "one changed byte at {position} of {length}");
                let bytes = heap.mk_char(&high, Encoding::Bytes).expect("mk_char");
                assert_ne!(latin1, bytes, "the encoding is part of the key");
            }
        }
        heap.allow_collection();
    }
}

/// The allocator reserves address space lazily, so without a bound a petabyte vector would be
/// handed out and fail only when touched. GNU R reports it as an allocation failure up front.
#[cfg(target_os = "linux")]
#[test]
fn a_vector_larger_than_the_machine_is_refused() {
    if std::fs::read("/proc/sys/vm/overcommit_memory").is_ok_and(|mode| mode.trim_ascii() == b"1") {
        return;
    }
    let mut heap = Heap::new();
    unsafe {
        let length = 1isize << 47;
        assert!(matches!(
            heap.alloc_vector(SexpType::Real, length),
            Err(HeapError::CannotAllocate { .. })
        ));
        assert!(heap.alloc_vector(SexpType::Real, 1 << 20).is_ok());
    }
}

#[test]
fn weak_references_follow_ephemeron_rules() {
    let mut heap = Heap::new();
    unsafe {
        let nil = heap.nil();
        let key = heap.alloc_environment(nil).expect("env");
        let value = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.root(key);
        let weak = heap
            .alloc_weak_ref(key, value, nil, 0, false)
            .expect("weak");
        heap.root(weak);
        heap.collect(Collection::Major);
        assert_eq!(
            weak.weak_value(),
            value,
            "the value lives while the key does"
        );
        heap.release_handles(0);
        heap.root(weak);
        heap.collect(Collection::Major);
        assert_eq!(
            weak.weak_key(),
            nil,
            "a dead key without a finalizer clears the reference"
        );
        assert_eq!(weak.weak_value(), nil);

        let key = heap.alloc_environment(nil).expect("env");
        let weak = heap
            .alloc_weak_ref(key, nil, nil, 0x1234, false)
            .expect("weak");
        heap.collect(Collection::Major);
        let ready = heap.take_ready_finalizer(u64::MAX).map(|(_, weak)| weak);
        assert_eq!(ready, Some(weak));
        assert_eq!(
            weak.weak_key(),
            key,
            "the key survives until its finalizer runs"
        );
        assert_eq!(key.kind(), SexpType::Environment);
    }
}

/// A reference whose finalizer ran early (`R_RunWeakRefFinalizer`) leaves the registry, so it
/// neither stays alive for the rest of the session nor runs again at exit.
#[test]
fn a_cleared_weak_reference_leaves_the_registry() {
    let mut heap = Heap::new();
    unsafe {
        let nil = heap.nil();
        let key = heap.alloc_environment(nil).expect("env");
        heap.root(key);
        let weak = heap
            .alloc_weak_ref(key, nil, nil, 0x1234, true)
            .expect("weak");
        heap.clear_weak_ref(weak);
        heap.collect(Collection::Major);
        assert!(!heap.finalizers_ready());
        heap.finalize_at_exit();
        assert!(!heap.finalizers_ready());

        let unkeyed = heap
            .alloc_weak_ref(nil, nil, nil, 0x1234, true)
            .expect("weak");
        heap.root(unkeyed);
        heap.collect(Collection::Major);
        heap.finalize_at_exit();
        assert!(
            !heap.finalizers_ready(),
            "a reference with a NULL key is never registered"
        );
    }
}

#[test]
fn environments_bind_look_up_and_remove() {
    let mut heap = Heap::new();
    unsafe {
        let global = heap.known().global_env;
        let values: Vec<Sexp> = (0..20)
            .map(|index| {
                let symbol = heap
                    .install(format!("v{index}").as_bytes())
                    .expect("install");
                let value = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
                *value.slice_mut::<i32>().first_mut().expect("one") = index;
                heap.define(global, symbol, value).expect("define");
                value
            })
            .collect();
        heap.collect(Collection::Major);
        for (index, value) in values.iter().enumerate() {
            let symbol = heap
                .install(format!("v{index}").as_bytes())
                .expect("install");
            assert_eq!(
                heap.frame_cell(global, symbol).expect("bound").cdr(),
                *value
            );
        }
        let v3 = heap.install(b"v3").expect("install");
        assert_eq!(heap.remove_binding(global, v3), Ok(true));
        assert!(heap.frame_cell(global, v3).is_none());
        let v4 = heap.install(b"v4").expect("install");
        assert_eq!(heap.frame_cell(global, v4).expect("bound").cdr(), values[4]);

        // Removing most bindings compacts the frame; the survivors keep their insertion order
        // and stay reachable through a collection.
        let symbol = |heap: &mut Heap, index: usize| {
            heap.install(format!("v{index}").as_bytes())
                .expect("install")
        };
        for index in (5..20).filter(|index| index % 4 != 0) {
            let removed = symbol(&mut heap, index);
            assert_eq!(heap.remove_binding(global, removed), Ok(true));
            assert_eq!(heap.remove_binding(global, removed), Ok(false));
        }
        heap.collect(Collection::Major);
        let survivors = [0, 1, 2, 4, 8, 12, 16];
        let expected: Vec<Sexp> = survivors
            .iter()
            .map(|&index| symbol(&mut heap, index))
            .collect();
        assert_eq!(heap.bound_symbols(global), expected);
        for &index in &survivors {
            let bound = symbol(&mut heap, index);
            assert_eq!(
                heap.frame_cell(global, bound).expect("bound").cdr(),
                values[index]
            );
        }
        heap.define(global, v3, values[3]).expect("define");
        assert_eq!(heap.bound_symbols(global).last(), Some(&v3));

        let base = heap.known().base_env;
        let pi = heap.install(b"pi").expect("install");
        heap.define(base, pi, values[0]).expect("define");
        assert_eq!(
            pi.cdr().cdr(),
            values[0],
            "base bindings hang off the symbol"
        );
        assert_eq!(
            heap.frame_cell(heap.known().base_namespace, pi),
            heap.frame_cell(base, pi)
        );
        assert!(heap.frame_cell(global, pi).is_none());
    }
}

#[test]
fn the_protect_stack_reports_imbalance_in_gnu_r_words() {
    let mut heap = Heap::new();
    let nil = heap.nil();
    let stack = &mut heap.roots.protect;
    stack.protect(nil).expect("protect");
    let saved = stack.enter();
    stack.protect(nil).expect("protect");
    assert_eq!(
        stack.unprotect(2).map_err(|error| error.to_string()),
        Err("unprotect(): only 1 protected items, can't unprotect 2".into())
    );
    stack.protect(nil).expect("protect");
    assert_eq!(
        stack.leave(saved),
        3,
        "the depth before the region is cut back"
    );
    assert_eq!(stack.depth(), 1);
    stack.limit = 2;
    stack.protect(nil).expect("protect");
    assert_eq!(stack.protect(nil), Err(HeapError::ProtectOverflow));
}

#[test]
fn fuzz_arena_watermarks_nest() {
    for_each_seed(200, |seed| {
        let mut rng = SplitMix64(seed);
        let mut arena = Arena::default();
        let mut marks = Vec::new();
        let mut blocks: Vec<(usize, u8, usize)> = Vec::new();
        for _ in 0..60 {
            match rng.below(4) {
                0 => marks.push((arena.watermark(), blocks.len())),
                1 if !marks.is_empty() => {
                    let (mark, count) = marks.swap_remove(rng.below(marks.len()));
                    marks.retain(|(_, other)| *other <= count);
                    arena.reset(mark);
                    blocks.truncate(count);
                }
                _ => {
                    let large = rng.chance(1, 8);
                    let size = if large { 40_000 } else { 1 + rng.below(300) };
                    let block = arena.allocate(size).expect("allocate");
                    assert_eq!(
                        block.as_ptr() as usize % 16,
                        0,
                        "R_alloc blocks are aligned"
                    );
                    let fill = rng.next_u64() as u8;
                    unsafe { std::ptr::write_bytes(block.as_ptr(), fill, size) };
                    blocks.push((block.as_ptr() as usize, fill, size));
                }
            }
            for &(address, fill, size) in &blocks {
                let bytes = unsafe { std::slice::from_raw_parts(address as *const u8, size) };
                assert!(
                    bytes.iter().all(|byte| *byte == fill),
                    "a live block was overwritten"
                );
            }
            let encoded = Arena::encode(arena.watermark());
            assert_eq!(Arena::decode(encoded), arena.watermark());
        }
    });
}

#[test]
fn bump_runs_fill_the_holes_a_collection_leaves() {
    let mut heap = Heap::new();
    unsafe {
        // Frees what the heap's own start left behind, so the only holes are the test's.
        heap.collect(Collection::Major);
        let count = 3000;
        let kept = heap
            .alloc_vector(SexpType::List, count as isize)
            .expect("alloc");
        heap.root(kept);
        for index in 0..count * 2 {
            let scalar = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            scalar.slice_mut::<i32>()[0] = index as i32;
            // Every other object dies, so the survivors leave runs of one free slot.
            if index % 2 == 0 {
                heap.set_element(kept, index / 2, scalar);
            }
        }
        heap.collect(Collection::Minor);
        let pages = heap.stats().pages;
        let fresh = heap
            .alloc_vector(SexpType::List, count as isize)
            .expect("alloc");
        heap.root(fresh);
        for index in 0..count {
            let scalar = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            scalar.slice_mut::<i32>()[0] = -(index as i32) - 1;
            heap.set_element(fresh, index, scalar);
        }
        heap.collect(Collection::Minor);
        assert_eq!(
            heap.stats().pages,
            pages,
            "the holes left room for every new object"
        );
        for index in 0..count {
            assert_eq!(kept.element(index).slice::<i32>(), &[(index * 2) as i32]);
            assert_eq!(fresh.element(index).slice::<i32>(), &[-(index as i32) - 1]);
        }
    }
}

#[test]
fn a_reserved_batch_survives_the_collections_that_follow_it() {
    let mut heap = Heap::new();
    unsafe {
        heap.update_policy(|policy| {
            policy.stress = GcStress::EveryAllocation;
            policy.verify = true;
        });
        let count = 200;
        let kept = heap
            .alloc_vector(SexpType::List, count as isize)
            .expect("alloc");
        heap.root(kept);
        for index in 0..count {
            let value = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            value.slice_mut::<i32>()[0] = index as i32;
            // Only `value` and `kept` are rooted while the batch is built, so the reservation's
            // own collection must keep `value` and nothing in the batch may collect.
            heap.reserve(ENVIRONMENT_BYTES + 2 * TRIPLE_BYTES, &[value]);
            let nil = heap.nil();
            let env = heap.alloc_environment_uncollected(nil, 1).expect("alloc");
            let inner = heap.cons_uncollected(value, nil).expect("alloc");
            let outer = heap.cons_uncollected(env, inner).expect("alloc");
            heap.set_element(kept, index, outer);
        }
        heap.collect(Collection::Major);
        for index in 0..count {
            let outer = kept.element(index);
            assert_eq!(outer.car().kind(), SexpType::Environment);
            assert_eq!(outer.cdr().car().slice::<i32>(), &[index as i32]);
        }
    }
}

/// The intern table against a model through growth, removal by minor and major collections,
/// and the rebuilds that drop its tombstones: a rooted string always interns to itself, and
/// after a major collection the table holds exactly the strings still rooted.
#[test]
fn fuzz_the_intern_table_keeps_exactly_the_surviving_strings() {
    for_each_seed(3, |seed| {
        let mut random = SplitMix64(0x5EED_7AB1E ^ seed);
        let mut heap = Heap::new();
        unsafe {
            let base = heap.string_count();
            let base_mark = heap.handle_mark();
            let mut rooted: Vec<(Vec<u8>, Sexp)> = Vec::new();
            for round in 0..8 {
                for _ in 0..random.below(20_000) {
                    // One string in a hundred is longer than the largest small-object slot, so the
                    // large strings' own young list is exercised too.
                    let padding = if random.chance(1, 100) { 3000 } else { 0 };
                    let bytes = format!("s{round}_{}{}", random.below(50_000), "x".repeat(padding))
                        .into_bytes();
                    let string = heap.mk_char(&bytes, Encoding::Native).unwrap();
                    if random.chance(1, 4) {
                        heap.root(string);
                        rooted.push((bytes, string));
                    }
                }
                rooted.retain(|_| !random.chance(1, 3));
                // The kept strings move into one list while every string is still rooted.
                let holder = heap
                    .alloc_vector(SexpType::List, rooted.len() as isize)
                    .unwrap();
                for (index, (_, string)) in rooted.iter().enumerate() {
                    heap.set_element(holder, index, *string);
                }
                heap.release_handles(base_mark);
                heap.root(holder);
                let kind = if random.chance(1, 3) {
                    Collection::Major
                } else {
                    Collection::Minor
                };
                heap.collect(kind);
                for (bytes, string) in &rooted {
                    assert_eq!(heap.mk_char(bytes, Encoding::Native).unwrap(), *string);
                }
                if kind == Collection::Major {
                    let distinct: HashSet<&[u8]> =
                        rooted.iter().map(|(bytes, _)| bytes.as_slice()).collect();
                    assert_eq!(heap.string_count(), base + distinct.len(), "round {round}");
                }
            }
        }
    });
}

/// Large vectors that live across a minor collection are promoted, and in a loop like
/// `keep <- v > 0.5; s <- v[keep]; rm(s, keep)` they die right after. The heap must not let them
/// pile up past GNU R's bound: a limit that grows by a fifth once the live data fills 70% of it.
#[test]
fn dead_large_vectors_stay_within_the_heap_limit() {
    dead_large_vectors_stay_within_the_limit(false);
}

/// Collection stress spaces its major collections by live objects, so with many small live
/// objects a loop of large vectors runs only minor collections unless the byte escalation of
/// the ordinary schedule applies to stress too.
#[test]
fn dead_large_vectors_stay_within_the_heap_limit_under_stress() {
    dead_large_vectors_stay_within_the_limit(true);
}

fn dead_large_vectors_stay_within_the_limit(stress: bool) {
    const MEGABYTE: isize = 1 << 20;
    let mut heap = Heap::new();
    unsafe {
        let live = heap
            .alloc_vector(SexpType::Real, 48 * MEGABYTE / 8)
            .expect("alloc");
        heap.add_global_root(live);
        if stress {
            let small = heap.alloc_vector(SexpType::List, 20_000).expect("alloc");
            heap.add_global_root(small);
            for slot in 0..20_000 {
                let element = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
                heap.set_element(small, slot, element);
            }
            heap.update_policy(|policy| policy.stress = GcStress::EveryAllocation);
        }
        let mut peak = 0;
        for round in 0..40 {
            let mark = heap.handle_mark();
            // A mask, then two selections of it, each rooted while the round runs.
            for megabytes in [8, 4, 8] {
                let length = (megabytes + (round % 3)) * MEGABYTE / 8;
                let vector = heap.alloc_vector(SexpType::Real, length).expect("alloc");
                heap.root(vector);
                peak = peak.max(heap.allocated_bytes());
            }
            heap.release_handles(mark);
        }
        let live_peak = (48 + 22) << 20;
        assert!(
            peak <= live_peak * 2,
            "the heap reached {} MB for at most {} MB of live data",
            peak >> 20,
            live_peak >> 20
        );
    }
}

/// Vectors large enough for a mapping of their own reuse the mappings of dead ones, which hold
/// the dead vector's elements: a zeroed allocation must read as zero and every live vector
/// must keep its elements however the mappings are resized and recycled.
#[test]
fn fuzz_mapped_vectors_keep_their_elements() {
    for_each_seed(8, |seed| {
        let mut rng = SplitMix64(seed);
        let mut heap = Heap::new();
        let mut live: Vec<(Sexp, i32)> = Vec::new();
        unsafe {
            for _ in 0..60 {
                let length = (1 << 18) + rng.below(3 << 18);
                let vector = heap
                    .alloc_vector(SexpType::Integer, length as isize)
                    .expect("alloc");
                assert!(
                    vector.slice::<i32>().iter().all(|&value| value == 0),
                    "seed {seed}: a vector of {length} integers was not zeroed"
                );
                let fill = rng.next_u64() as i32;
                vector.slice_mut::<i32>().fill(fill);
                live.push((vector, fill));
                if rng.chance(1, 2) && !live.is_empty() {
                    live.swap_remove(rng.below(live.len()));
                }
                heap.release_handles(0);
                for &(vector, _) in &live {
                    heap.root(vector);
                }
                if rng.chance(1, 4) {
                    let kind = if rng.chance(1, 2) {
                        Collection::Major
                    } else {
                        Collection::Minor
                    };
                    heap.collect(kind);
                }
                for &(vector, fill) in &live {
                    assert!(
                        vector.slice::<i32>().iter().all(|&value| value == fill),
                        "seed {seed}: a live mapped vector changed"
                    );
                }
            }
        }
    });
}

/// Blocks through the mapping allocator, grown and shrunk across the mapping threshold in both
/// directions, keep their bytes, and zeroed ones read as zero, inside a huge-page guard and
/// outside one. A block is advised for huge pages only when it is mapped or grown inside a guard.
///
/// The guard counter is one for the process, so this is the only test of this binary that takes
/// a guard: another one running beside it would turn the advice on behind its back.
#[test]
fn fuzz_mapped_allocator_keeps_contents() {
    use std::alloc::{GlobalAlloc, Layout, System};
    let allocator = heap::large::Mapped(System);
    for_each_seed(8, |seed| {
        let mut rng = SplitMix64(seed);
        let _pages = rng.chance(1, 2).then(heap::large::huge_pages);
        let mut blocks: Vec<(*mut u8, Layout, u8)> = Vec::new();
        let size = |rng: &mut SplitMix64| match rng.below(3) {
            0 => 1 + rng.below(4096),
            1 => (1 << 20) - 64 + rng.below(128),
            _ => (1 << 20) + rng.below(3 << 20),
        };
        unsafe {
            for _ in 0..40 {
                let layout = Layout::from_size_align(size(&mut rng), 16).expect("layout");
                let fill = rng.next_u64() as u8;
                let block = if rng.chance(1, 2) {
                    let block = allocator.alloc_zeroed(layout);
                    assert!(!block.is_null(), "seed {seed}: alloc_zeroed failed");
                    let bytes = std::slice::from_raw_parts(block, layout.size());
                    assert!(
                        bytes.iter().all(|&byte| byte == 0),
                        "seed {seed}: a zeroed block of {} bytes was not zero",
                        layout.size()
                    );
                    block
                } else {
                    allocator.alloc(layout)
                };
                assert!(!block.is_null(), "seed {seed}: alloc failed");
                std::ptr::write_bytes(block, fill, layout.size());
                blocks.push((block, layout, fill));
                if rng.chance(1, 3) {
                    let index = rng.below(blocks.len());
                    let (block, layout, fill) = blocks[index];
                    let new_size = size(&mut rng);
                    let moved = allocator.realloc(block, layout, new_size);
                    assert!(
                        !moved.is_null(),
                        "seed {seed}: realloc to {new_size} failed"
                    );
                    let kept = std::slice::from_raw_parts(moved, layout.size().min(new_size));
                    assert!(
                        kept.iter().all(|&byte| byte == fill),
                        "seed {seed}: realloc from {} to {new_size} bytes lost the contents",
                        layout.size()
                    );
                    let new_layout = Layout::from_size_align(new_size, 16).expect("layout");
                    std::ptr::write_bytes(moved, fill, new_size);
                    blocks[index] = (moved, new_layout, fill);
                }
                if rng.chance(1, 3) {
                    let (block, layout, fill) = blocks.swap_remove(rng.below(blocks.len()));
                    let bytes = std::slice::from_raw_parts(block, layout.size());
                    assert!(
                        bytes.iter().all(|&byte| byte == fill),
                        "seed {seed}: a block of {} bytes changed",
                        layout.size()
                    );
                    allocator.dealloc(block, layout);
                }
            }
            for (block, layout, _) in blocks {
                allocator.dealloc(block, layout);
            }
        }
    });
    #[cfg(target_os = "linux")]
    unsafe {
        let layout = Layout::from_size_align(8 << 20, 16).expect("layout");
        let outside = allocator.alloc(layout);
        assert!(!outside.is_null());
        assert!(
            !advised_huge(outside),
            "a block mapped outside a guard asked for huge pages"
        );
        let pages = heap::large::huge_pages();
        let nested = heap::large::huge_pages();
        drop(nested);
        let inside = allocator.alloc(layout);
        assert!(!inside.is_null());
        // A kernel built without transparent huge pages refuses the advice.
        let supported = std::path::Path::new("/sys/kernel/mm/transparent_hugepage").exists();
        assert_eq!(
            advised_huge(inside),
            supported,
            "a block mapped inside a guard, after a nested guard ended"
        );
        let grown = allocator.realloc(outside, layout, 16 << 20);
        assert!(!grown.is_null());
        assert_eq!(
            advised_huge(grown),
            supported,
            "a block grown inside a guard"
        );
        drop(pages);
        let after = allocator.alloc(layout);
        assert!(!after.is_null());
        assert!(
            !advised_huge(after),
            "a block mapped after the last guard ended asked for huge pages"
        );
        allocator.dealloc(after, layout);
        allocator.dealloc(inside, layout);
        allocator.dealloc(
            grown,
            Layout::from_size_align(16 << 20, 16).expect("layout"),
        );
    }
}

/// Whether the mapping that holds `address` carries the kernel's huge-page advice flag.
#[cfg(target_os = "linux")]
fn advised_huge(address: *mut u8) -> bool {
    let maps = std::fs::read_to_string("/proc/self/smaps").expect("smaps");
    let address = address as usize;
    let mut inside = false;
    for line in maps.lines() {
        if let Some(flags) = line.strip_prefix("VmFlags:") {
            if inside {
                return flags.split_whitespace().any(|flag| flag == "hg");
            }
        } else if let Some((start, end)) = line
            .split_whitespace()
            .next()
            .and_then(|range| range.split_once('-'))
            .and_then(|(start, end)| {
                Some((
                    usize::from_str_radix(start, 16).ok()?,
                    usize::from_str_radix(end, 16).ok()?,
                ))
            })
        {
            inside = (start..end).contains(&address);
        }
    }
    panic!("no mapping holds {address:#x}");
}

#[test]
fn heap_growth_follows_gnu_r_variables() {
    use heap::HeapGrowth;
    let growth = |pairs: &[(&str, &str)]| {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        HeapGrowth::from_environment(move |name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    };
    assert_eq!(growth(&[]), HeapGrowth::DEFAULT);
    assert_eq!(growth(&[("R_GC_MEM_GROW", "0")]).grow_increment, 0.0);
    let aggressive = growth(&[("R_GC_MEM_GROW", "3")]);
    assert_eq!(
        (aggressive.grow_fraction, aggressive.grow_increment),
        (0.5, 0.4)
    );
    // Out of range, as GNU R ignores it.
    assert_eq!(growth(&[("R_GC_GROWFRAC", "0.9")]), HeapGrowth::DEFAULT);
    assert_eq!(growth(&[("R_GC_GROWFRAC", "0.4")]).grow_fraction, 0.4);
    let specific = growth(&[("R_GC_GROWINCRFRAC", "0.1"), ("R_GC_VGROWINCRFRAC", "0.6")]);
    assert_eq!(specific.grow_increment, 0.6);

    const MEGABYTE: usize = 1 << 20;
    let minimum = 64 * MEGABYTE;
    let default = HeapGrowth::DEFAULT;
    // The need counts the fifth of the minimum a minor collection keeps free. A need past the
    // limit raises it to the need, then by a fifth plus GNU R's smallest step.
    let need = 100 * MEGABYTE + minimum / 5;
    let grown = default.next_limit(minimum, 100 * MEGABYTE, minimum, false);
    assert_eq!(grown, (need as f64 * 1.2) as usize + 640_000);
    // A live set of 44 MiB fills 69% of 64 MiB, but with the free fifth it fills 89%, so the
    // limit grows instead of leaving every later minor collection to escalate.
    assert_eq!(
        default.next_limit(minimum, 44 * MEGABYTE, minimum, false),
        minimum + minimum / 5 + 640_000
    );
    // A major collection that a full heap forced before a limit's worth of vectors was
    // allocated since the last one grows the limit however little survived.
    assert_eq!(
        default.next_limit(80 * MEGABYTE, 37 * MEGABYTE, minimum, true),
        96 * MEGABYTE + 640_000
    );
    // Between 30% and 70% full, the limit holds.
    assert_eq!(
        default.next_limit(200 * MEGABYTE, 100 * MEGABYTE, minimum, false),
        200 * MEGABYTE
    );
    // Below 30% it shrinks by a fifth, never below the minimum.
    assert_eq!(
        default.next_limit(500 * MEGABYTE, 100 * MEGABYTE, minimum, false),
        400 * MEGABYTE
    );
    assert_eq!(
        default.next_limit(70 * MEGABYTE, MEGABYTE, minimum, false),
        minimum
    );
    // Without growth, the limit rises only to the need plus GNU R's smallest step.
    let tight = growth(&[("R_GC_MEM_GROW", "0")]);
    assert_eq!(
        tight.next_limit(minimum, 100 * MEGABYTE, minimum, false),
        need + 640_000
    );
}

/// A namespace load tenures what the session keeps, so while one runs the small-object heap
/// may fill twice as far before a minor collection escalates, and when it ends the limit is
/// re-based on what it kept instead of the next collection retracing all of it.
#[test]
fn a_namespace_load_defers_major_collections_until_it_ends() {
    let majors = |loading: bool| unsafe {
        let mut heap = Heap::new();
        let count: usize = 1_500_000;
        let kept = heap
            .alloc_vector(SexpType::List, count as isize)
            .expect("alloc");
        heap.add_global_root(kept);
        if loading {
            heap.enter_namespace_load();
        }
        for slot in 0..count {
            let element = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            heap.set_element(kept, slot, element);
        }
        let during = heap.stats().major_collections;
        if loading {
            heap.leave_namespace_load();
        }
        // Garbage after the load: the re-based limit keeps it to minor collections.
        for _ in 0..count {
            heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        }
        (during, heap.stats().major_collections)
    };
    let (during, after) = majors(false);
    assert!(
        during > 0,
        "the plain run never escalated, so it tests nothing"
    );
    assert!(after >= during);
    assert_eq!(majors(true), (0, 0));
}

/// The string and symbol tables against a reference map. Random strings in every encoding are
/// interned, kept or dropped, and collected at random points; random names are installed, past
/// the point where the symbol table grows. A string the reference still holds must intern to the
/// same object, a new one must differ from every live string, and each symbol must be found by
/// its name and stay the only symbol with that name.
fn run_interning(seed: u64, steps: usize, stress: bool) {
    use std::collections::HashMap;
    let mut rng = SplitMix64(seed);
    let mut heap = Heap::new();
    heap.update_policy(|policy| {
        policy.young_limit = 4096 + rng.below(64 * 1024);
        if stress {
            policy.stress = GcStress::EveryAllocation;
        }
    });
    let encodings = [
        Encoding::Native,
        Encoding::Utf8,
        Encoding::Latin1,
        Encoding::Bytes,
    ];
    let text = |rng: &mut SplitMix64, longest: usize| -> Vec<u8> {
        // A small alphabet makes repeats common; lengths cross the scan's 4, 8 and 16-byte paths.
        let length = rng.below(longest + 1);
        (0..length)
            .map(|_| b"ab_.Z9\xc3\xa9\xff"[rng.below(9)])
            .collect()
    };
    let mut strings: HashMap<(Vec<u8>, u32), Sexp> = HashMap::new();
    let mut symbols: HashMap<Vec<u8>, Sexp> = HashMap::new();
    let initial_symbols = heap.symbol_count();
    unsafe {
        let check_symbol =
            |heap: &mut Heap, symbols: &mut HashMap<Vec<u8>, Sexp>, name: Vec<u8>| {
                let symbol = heap.install(&name).expect("install");
                assert_eq!(symbol.kind(), SexpType::Symbol);
                assert_eq!(
                    symbol.car().bytes(),
                    name.as_slice(),
                    "a symbol's print name"
                );
                assert_eq!(heap.find_symbol(&name), Some(symbol));
                match symbols.get(&name) {
                    Some(&known) => assert_eq!(symbol, known, "a name installed twice"),
                    None => {
                        assert!(
                            !symbols.values().any(|&other| other == symbol),
                            "two names share a symbol"
                        );
                        symbols.insert(name, symbol);
                    }
                }
            };
        // Enough names to grow the symbol table at least once in most seeds.
        for _ in 0..rng.below(6000) {
            let mut name = b"fz_".to_vec();
            name.extend(text(&mut rng, 10));
            check_symbol(&mut heap, &mut symbols, name);
        }
        for _ in 0..steps {
            match rng.below(10) {
                0..=4 => {
                    let bytes = text(&mut rng, 24);
                    let encoding = encodings[rng.below(encodings.len())];
                    let string = heap.mk_char(&bytes, encoding).expect("mk_char");
                    assert_eq!(string.kind(), SexpType::Char);
                    assert_eq!(string.bytes(), bytes.as_slice());
                    // ASCII text is one string in every encoding, stored unmarked.
                    let marked = if bytes.is_ascii() {
                        Encoding::Native
                    } else {
                        encoding
                    };
                    assert_eq!(Encoding::of(string), marked, "the encoding of {bytes:?}");
                    let key = (bytes, marked as u32);
                    match strings.get(&key) {
                        Some(&known) => assert_eq!(string, known, "{key:?} interned twice"),
                        None => {
                            assert!(
                                !strings.values().any(|&other| other == string),
                                "{key:?} is another live string"
                            );
                            if rng.chance(2, 3) {
                                heap.root(string);
                                strings.insert(key, string);
                            }
                        }
                    }
                }
                5 | 6 => {
                    let mut name = b"fz_".to_vec();
                    name.extend(text(&mut rng, 10));
                    check_symbol(&mut heap, &mut symbols, name);
                }
                7 if !strings.is_empty() => {
                    let key = strings.keys().nth(rng.below(strings.len())).cloned();
                    if let Some(key) = key {
                        strings.remove(&key);
                    }
                }
                _ => {
                    heap.release_handles(0);
                    for &string in strings.values() {
                        heap.root(string);
                    }
                    let kind = match rng.below(4) {
                        0 => Collection::Major,
                        1 => Collection::Intermediate,
                        _ => Collection::Minor,
                    };
                    heap.collect(kind);
                    for ((bytes, _), &string) in &strings {
                        assert_eq!(string.kind(), SexpType::Char, "a live string was freed");
                        assert_eq!(string.bytes(), bytes.as_slice());
                    }
                }
            }
        }
        for ((bytes, encoding), &string) in &strings {
            let encoding = Encoding::from_code(*encoding).expect("an encoding");
            assert_eq!(heap.mk_char(bytes, encoding).expect("mk_char"), string);
        }
        for (name, &symbol) in &symbols {
            assert_eq!(heap.find_symbol(name), Some(symbol));
        }
        assert_eq!(heap.symbol_count(), initial_symbols + symbols.len());
    }
}

#[test]
fn fuzz_interning_agrees_with_a_reference_map() {
    for_each_seed(24, |seed| run_interning(seed, 1500, false));
}

#[test]
fn fuzz_interning_agrees_with_a_reference_map_under_stress() {
    for_each_seed(4, |seed| run_interning(500 + seed, 300, true));
}

#[test]
fn a_preserved_object_needs_as_many_releases_as_preserves() {
    let mut heap = Heap::new();
    unsafe {
        let twice = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        *twice.slice_mut::<i32>().first_mut().expect("one element") = 2;
        let once = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        *once.slice_mut::<i32>().first_mut().expect("one element") = 1;
        heap.preserve(twice);
        heap.preserve(once);
        heap.preserve(twice);
        heap.release(twice);
        heap.collect(Collection::Major);
        assert!(heap.is_preserved(twice));
        assert_eq!(twice.slice::<i32>(), &[2]);
        heap.release(once);
        assert!(!heap.is_preserved(once));
        heap.collect(Collection::Major);
        assert_eq!(twice.slice::<i32>(), &[2]);
        heap.release(twice);
        assert!(!heap.is_preserved(twice));
        // Releasing what is not preserved does nothing, as in GNU R.
        heap.release(twice);
        assert!(!heap.is_preserved(twice));
    }
}

#[test]
fn an_escalation_skips_an_intermediate_collection_that_freed_nothing_before() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| {
        policy.young_limit = 64 * 1024;
        policy.node_limit = 1024 * 1024;
        policy.min_node_limit = 1024 * 1024;
    });
    unsafe {
        // A program building a structure it keeps: what each minor collection promotes is
        // still live at the next escalation.
        let list = heap.alloc_vector(SexpType::List, 200_000).expect("alloc");
        heap.add_global_root(list);
        for index in 0..200_000 {
            let element = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
            *element.slice_mut::<i32>().first_mut().expect("one element") = index;
            heap.set_element(list, index as usize, element);
        }
        let stats = heap.stats();
        assert!(stats.major_collections >= 2, "{stats:?}");
        assert_eq!(stats.intermediate_collections, 1, "{stats:?}");
        assert_eq!(list.element(199_999).slice::<i32>(), &[199_999]);
    }
}

/// A tenured list that dies keeps what it holds alive through the remembered set until a major
/// collection, so an intermediate collection frees almost nothing that a major one finds dead.
/// What a major collection frees must not convince the next escalation to try an intermediate
/// one, yet an intermediate one still runs now and then to measure again.
#[test]
fn an_escalation_learns_only_from_intermediate_collections() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| {
        policy.young_limit = 64 * 1024;
        policy.node_limit = 1024 * 1024;
        policy.min_node_limit = 1024 * 1024;
    });
    unsafe {
        let holder = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.add_global_root(holder);
        for round in 0..40 {
            let batch = heap.alloc_vector(SexpType::List, 20_000).expect("alloc");
            heap.set_element(holder, 0, batch);
            for index in 0..20_000 {
                let element = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
                *element.slice_mut::<i32>().first_mut().expect("one element") = round;
                heap.set_element(batch, index, element);
            }
        }
        // Learning from major collections tried an intermediate one before every other major.
        let stats = heap.stats();
        assert!(
            stats.intermediate_collections * 3 <= stats.major_collections,
            "{stats:?}"
        );
        assert!(stats.intermediate_collections >= 2, "{stats:?}");
        assert_eq!(holder.element(0).element(19_999).slice::<i32>(), &[39]);
        // The program changes phase: batches small enough to die before a deeper collection
        // tenures them, which an intermediate collection frees. The retry measures that, and
        // escalations go back to intermediate collections.
        for round in 0..400 {
            let batch = heap.alloc_vector(SexpType::List, 2_000).expect("alloc");
            heap.set_element(holder, 0, batch);
            for index in 0..2_000 {
                let element = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
                *element.slice_mut::<i32>().first_mut().expect("one element") = round;
                heap.set_element(batch, index, element);
            }
        }
        // Without the retry this phase ran only major collections.
        let after = heap.stats();
        let intermediate = after.intermediate_collections - stats.intermediate_collections;
        let major = after.major_collections - stats.major_collections;
        assert!(intermediate > major, "{stats:?}\n{after:?}");
        assert_eq!(holder.element(0).element(1_999).slice::<i32>(), &[399]);
    }
}

/// Under collection stress the collector poisons each object it frees and holds its memory back
/// from reuse, so a stale reference reads poison instead of the object that would otherwise
/// take the slot at the next allocation, and in a debug build asking its kind panics.
#[test]
fn stress_quarantines_and_poisons_freed_objects() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.stress = GcStress::Young);
    unsafe {
        let small = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        let large = heap.alloc_vector(SexpType::Real, 1 << 16).expect("alloc");
        let mut later = Vec::new();
        for _ in 0..64 {
            later.push(heap.alloc_vector(SexpType::Integer, 1).expect("alloc"));
            later.push(heap.alloc_vector(SexpType::Real, 1 << 16).expect("alloc"));
        }
        assert!(
            !later.contains(&small),
            "a quarantined slot is not handed out again"
        );
        assert!(
            !later.contains(&large),
            "quarantined large memory is not handed out again"
        );
        assert!(small.is_poisoned() && large.is_poisoned());
        // Only debug builds check the kind byte, since the check costs every call.
        if cfg!(debug_assertions) {
            let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| small.kind()));
            assert!(read.is_err(), "the kind of a freed object panics");
        }
    }
    // Turning stress off gives the quarantined memory back.
    heap.update_policy(|policy| policy.stress = GcStress::Off);
}

#[test]
#[should_panic(expected = "protect stack entry 0 of 1 is")]
fn the_verifier_names_a_protect_stack_entry_that_holds_a_freed_object() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let stale = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.collect(Collection::Minor);
        heap.roots.protect.protect(stale).expect("protect");
        heap.collect(Collection::Minor);
    }
}

// A build with debug assertions reports the freed object when it is rooted, and any other build
// at the next collection.
#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "a value being rooted is"))]
#[cfg_attr(not(debug_assertions), should_panic(expected = "handle 0 of 1 is"))]
fn the_verifier_names_a_handle_to_a_freed_object() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let stale = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.collect(Collection::Minor);
        heap.root(stale);
        heap.collect(Collection::Minor);
    }
}

#[test]
#[should_panic(expected = "as element 0, which is an object that collection 1 freed")]
fn the_verifier_says_a_stale_reference_points_at_a_freed_object() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let stale = heap.alloc_vector(SexpType::Integer, 1).expect("alloc");
        heap.collect(Collection::Minor);
        let holder = heap.alloc_vector(SexpType::List, 1).expect("alloc");
        heap.root(holder);
        *holder.slice_mut::<Sexp>().first_mut().expect("one element") = stale;
        heap.collect(Collection::Minor);
    }
}

#[test]
#[should_panic(
    expected = "as element 1, which is no address of the heap (the bits of the double 1)"
)]
fn the_verifier_reads_a_reference_that_is_no_object_as_the_number_stored_over_it() {
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    unsafe {
        let holder = heap.alloc_vector(SexpType::List, 2).expect("alloc");
        heap.root(holder);
        // What an element store of a double into a list's storage leaves behind.
        holder.data().cast::<f64>().add(1).write(1.0);
        heap.collect(Collection::Minor);
    }
}
