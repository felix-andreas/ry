//! Full collections against a model of a random object graph. Whatever was stored, dropped or
//! collected in between, a full collection finds exactly the objects the model reaches from its
//! roots, and finalizers of the others become ready newest first. Each seed of [`for_each_seed`]
//! is one random run.

#![allow(unsafe_op_in_unsafe_fn)]

use {
    heap::{
        Collection, Heap,
        object::{Sexp, SexpType},
    },
    std::collections::BTreeSet,
    syntax::testing::{SplitMix64, for_each_seed},
};

const SLOTS: usize = 3;

struct Node {
    object: Sexp,
    kind: SexpType,
    children: [Option<usize>; SLOTS],
    /// The weak reference that watches the object, and whether it has a finalizer.
    weak: Sexp,
    finalized: bool,
    dead: bool,
}

struct Graph {
    heap: Heap,
    nodes: Vec<Node>,
    names: Vec<Sexp>,
    bound: Vec<Option<usize>>,
    preserved: Vec<usize>,
}

impl Graph {
    unsafe fn store(&mut self, parent: usize, slot: usize, child: Option<usize>) {
        let nil = self.heap.nil();
        let object = self.nodes[parent].object;
        let value = child.map_or(nil, |child| self.nodes[child].object);
        let names = &self.names;
        match (self.nodes[parent].kind, slot) {
            (SexpType::List, slot) => self.heap.set_element(object, slot, value),
            (SexpType::Pairlist, 0) => self.heap.set_car(object, value),
            (SexpType::Pairlist, 1) => self.heap.set_cdr(object, value),
            (SexpType::Pairlist, _) => self.heap.set_tag(object, value),
            (_, slot) if child.is_none() => {
                self.heap
                    .remove_binding(object, names[slot])
                    .expect("unlocked");
            }
            (_, slot) => self
                .heap
                .define(object, names[slot], value)
                .expect("defined"),
        }
        self.nodes[parent].children[slot] = child;
    }

    fn reached(&self) -> BTreeSet<usize> {
        let mut reached = BTreeSet::new();
        let mut stack: Vec<usize> = self.bound.iter().flatten().copied().collect();
        stack.extend(&self.preserved);
        while let Some(node) = stack.pop() {
            if reached.insert(node) {
                stack.extend(self.nodes[node].children.iter().flatten());
            }
        }
        reached
    }

    /// Collects, runs the finalizers that became ready, and checks them. A full collection must
    /// find exactly the nodes the model does not reach.
    unsafe fn collect(&mut self, kind: Collection) {
        if kind == Collection::Major {
            // The native call that wrote through a pointer has returned.
            self.heap.retire_escaped();
        }
        self.heap.collect(kind);
        let mut limit = u64::MAX;
        let mut ran = Vec::new();
        while let Some((registration, weak)) = self.heap.take_ready_finalizer(limit) {
            assert!(registration < limit, "finalizers run newest first");
            limit = registration;
            self.heap.clear_weak_ref(weak);
            ran.push(weak);
        }
        let reached = self.reached();
        if kind != Collection::Major {
            for (index, node) in self.nodes.iter_mut().enumerate() {
                if ran.contains(&node.weak) {
                    assert!(!reached.contains(&index), "node {index} is alive");
                    node.dead = true;
                }
            }
            return;
        }
        let nil = self.heap.nil();
        let mut due = Vec::new();
        for (index, node) in self
            .nodes
            .iter_mut()
            .enumerate()
            .filter(|(_, node)| !node.dead)
        {
            node.dead = !reached.contains(&index);
            assert_eq!(node.weak.weak_key() == nil, node.dead, "node {index}");
            if node.finalized && node.dead {
                due.push(node.weak);
            }
        }
        due.reverse();
        assert_eq!(ran, due);
    }

    fn pick(&self, rng: &mut SplitMix64) -> Option<usize> {
        let alive: Vec<usize> = self.reached().into_iter().collect();
        (!alive.is_empty()).then(|| alive[rng.below(alive.len())])
    }
}

unsafe fn run(seed: u64) {
    let mut rng = SplitMix64(seed);
    let mut heap = Heap::new();
    heap.update_policy(|policy| policy.verify = true);
    let global = heap.known().global_env;
    let nil = heap.nil();
    let names: Vec<Sexp> = (0..8)
        .map(|name| {
            heap.install(format!("n{name}").as_bytes())
                .expect("installed")
        })
        .collect();
    let mut graph = Graph {
        heap,
        nodes: Vec::new(),
        bound: vec![None; names.len()],
        names,
        preserved: Vec::new(),
    };
    for _ in 0..60 + rng.below(200) {
        match rng.below(16) {
            0..4 => {
                let kind =
                    [SexpType::List, SexpType::Pairlist, SexpType::Environment][rng.below(3)];
                let object = match kind {
                    SexpType::List => graph.heap.alloc_vector(kind, SLOTS as isize),
                    SexpType::Pairlist => graph.heap.alloc_triple(kind, nil, nil, nil),
                    _ => graph.heap.alloc_environment(nil),
                }
                .expect("allocated");
                let mark = graph.heap.handle_mark();
                graph.heap.root(object);
                let finalized = rng.chance(1, 3);
                let weak = graph
                    .heap
                    .alloc_weak_ref(object, nil, nil, usize::from(finalized), false)
                    .expect("allocated");
                graph.heap.preserve(weak);
                let children = [None; SLOTS];
                let (index, dead) = (graph.nodes.len(), false);
                graph.nodes.push(Node {
                    object,
                    kind,
                    children,
                    weak,
                    finalized,
                    dead,
                });
                let parent = graph.pick(&mut rng);
                match parent {
                    Some(parent) if rng.chance(3, 4) => {
                        graph.store(parent, rng.below(SLOTS), Some(index));
                    }
                    _ => bind(&mut graph, global, rng.below(8), Some(index)),
                }
                graph.heap.release_handles(mark);
            }
            4..8 => {
                if let Some(parent) = graph.pick(&mut rng) {
                    let child = graph.pick(&mut rng).filter(|_| rng.chance(3, 4));
                    graph.store(parent, rng.below(SLOTS), child);
                }
            }
            8 => {
                let node = graph.pick(&mut rng).filter(|_| rng.chance(1, 2));
                bind(&mut graph, global, rng.below(8), node);
            }
            9 => {
                if let Some(node) = graph.pick(&mut rng) {
                    graph.heap.preserve(graph.nodes[node].object);
                    graph.preserved.push(node);
                }
            }
            10 if !graph.preserved.is_empty() => {
                let node = graph
                    .preserved
                    .swap_remove(rng.below(graph.preserved.len()));
                graph.heap.release(graph.nodes[node].object);
            }
            11 => {
                // A native write through the element pointer, which no barrier sees.
                if let Some(parent) = graph.pick(&mut rng)
                    && graph.nodes[parent].kind == SexpType::List
                {
                    let child = graph.pick(&mut rng);
                    let object = graph.nodes[parent].object;
                    graph.heap.escape(object, true);
                    let slot = rng.below(SLOTS);
                    *(object.data() as *mut Sexp).add(slot) =
                        child.map_or(nil, |child| graph.nodes[child].object);
                    graph.nodes[parent].children[slot] = child;
                }
            }
            12 => graph.collect(Collection::Minor),
            13 => graph.collect(Collection::Intermediate),
            _ => graph.collect(Collection::Major),
        }
    }
}

unsafe fn bind(graph: &mut Graph, global: Sexp, name: usize, node: Option<usize>) {
    match node {
        Some(node) => {
            let object = graph.nodes[node].object;
            graph
                .heap
                .define(global, graph.names[name], object)
                .expect("defined");
        }
        None => {
            graph
                .heap
                .remove_binding(global, graph.names[name])
                .expect("unlocked");
        }
    }
    graph.bound[name] = node;
}

#[test]
fn fuzz_full_collections_find_what_a_model_reaches() {
    // SAFETY: every handle the run passes on is of a node its model reaches, which is alive.
    for_each_seed(400, |seed| unsafe { run(seed) });
}
