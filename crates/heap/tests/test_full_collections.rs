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
/// How far apart the slots of a long list are. A list that long has a card per stretch of
/// elements.
const STRIDE: usize = 1500;

struct Node {
    object: Sexp,
    kind: SexpType,
    /// The distance between a list's slots, and how many of them its length covers.
    stride: usize,
    length: usize,
    children: [Option<usize>; SLOTS],
    /// What the weak reference keeps alive while the object lives.
    value: Option<usize>,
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
    /// The nodes that handles root, which are gone when the frame that made them ends.
    held: Vec<usize>,
    /// Whether a native call runs that took a pointer to a list's elements. Until it returns, a
    /// collection may keep what the list lost.
    escaping: bool,
}

impl Graph {
    unsafe fn store(&mut self, parent: usize, slot: usize, child: Option<usize>) {
        let nil = self.heap.nil();
        let object = self.nodes[parent].object;
        let value = child.map_or(nil, |child| self.nodes[child].object);
        let names = &self.names;
        match (self.nodes[parent].kind, slot) {
            (SexpType::List, slot) => {
                if slot >= self.nodes[parent].length {
                    return;
                }
                let index = slot * self.nodes[parent].stride;
                self.heap.set_element(object, index, value);
            }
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

    /// A native write through a pointer to a list's elements, which no barrier sees. Packages
    /// also write through read-only ones.
    unsafe fn write_through_pointer(
        &mut self,
        parent: usize,
        slot: usize,
        child: Option<usize>,
        writable: bool,
    ) {
        let node = &self.nodes[parent];
        if node.kind != SexpType::List || slot >= node.length {
            return;
        }
        self.heap.escape(node.object, writable);
        self.escaping = true;
        *(node.object.data() as *mut Sexp).add(slot * node.stride) =
            child.map_or(self.heap.nil(), |child| self.nodes[child].object);
        self.nodes[parent].children[slot] = child;
    }

    unsafe fn resize(&mut self, node: usize, length: usize) {
        let node = &mut self.nodes[node];
        if node.kind != SexpType::List {
            return;
        }
        self.heap
            .resize_vector(node.object, (length * node.stride) as isize)
            .expect("within the capacity");
        node.length = length;
        node.children[length..].fill(None);
    }

    /// The outermost native call returns.
    unsafe fn end_escapes(&mut self) {
        self.heap.retire_escaped();
        self.escaping = false;
    }

    fn reached(&self) -> BTreeSet<usize> {
        let mut reached = BTreeSet::new();
        let mut stack: Vec<usize> = self.bound.iter().flatten().copied().collect();
        stack.extend(&self.preserved);
        stack.extend(&self.held);
        while let Some(node) = stack.pop() {
            if reached.insert(node) {
                stack.extend(self.nodes[node].children.iter().flatten());
                stack.extend(self.nodes[node].value);
            }
        }
        reached
    }

    /// Collects, runs the finalizers that became ready, and checks them. Outside a native call, a
    /// full collection must find exactly the nodes the model does not reach.
    unsafe fn collect(&mut self, kind: Collection) {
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
        if kind != Collection::Major || self.escaping {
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
    // Half the runs show what the model finds by itself.
    let verify = rng.chance(1, 2);
    heap.update_policy(|policy| policy.verify = verify);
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
        held: Vec::new(),
        escaping: false,
    };
    let frame = graph.heap.handle_mark();
    for _ in 0..60 + rng.below(200) {
        match rng.below(22) {
            0..4 => {
                let kind =
                    [SexpType::List, SexpType::Pairlist, SexpType::Environment][rng.below(3)];
                let stride = if rng.chance(1, 3) { STRIDE } else { 1 };
                let object = match kind {
                    SexpType::List => graph
                        .heap
                        .alloc_resizable_vector(kind, (SLOTS * stride) as isize),
                    SexpType::Pairlist => graph.heap.alloc_triple(kind, nil, nil, nil),
                    _ => graph.heap.alloc_environment(nil),
                }
                .expect("allocated");
                let mark = graph.heap.handle_mark();
                graph.heap.root(object);
                let finalized = rng.chance(1, 3);
                let value = graph.pick(&mut rng).filter(|_| rng.chance(1, 4));
                let kept = value.map_or(nil, |value| graph.nodes[value].object);
                let weak = graph
                    .heap
                    .alloc_weak_ref(object, kept, nil, usize::from(finalized), false)
                    .expect("allocated");
                graph.heap.preserve(weak);
                let (index, dead) = (graph.nodes.len(), false);
                graph.nodes.push(Node {
                    object,
                    kind,
                    stride,
                    length: SLOTS,
                    children: [None; SLOTS],
                    value,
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
            11 | 12 => {
                if let Some(parent) = graph.pick(&mut rng) {
                    let child = graph.pick(&mut rng).filter(|_| rng.chance(3, 4));
                    graph.write_through_pointer(parent, rng.below(SLOTS), child, rng.chance(1, 2));
                }
            }
            13 => {
                if let Some(node) = graph.pick(&mut rng) {
                    graph.resize(node, rng.below(SLOTS + 1));
                }
            }
            14 => {
                if let Some(node) = graph.pick(&mut rng) {
                    graph.heap.root(graph.nodes[node].object);
                    graph.held.push(node);
                }
            }
            15 => {
                graph.heap.release_handles(frame);
                graph.held.clear();
            }
            16 => graph.collect(Collection::Minor),
            17 => graph.collect(Collection::Intermediate),
            18 => graph.end_escapes(),
            19 => {
                graph.end_escapes();
                graph.collect(Collection::Major);
            }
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
    for_each_seed(4000, |seed| unsafe { run(seed) });
}

/// What native code does with a list whose last element only the list holds, inside one call.
type NativeCall = unsafe fn(&mut Heap, Sexp);

/// `R_resizeVector` on a list whose elements the call reads.
unsafe fn shorten(heap: &mut Heap, list: Sexp) {
    heap.escape(list, false);
    heap.resize_vector(list, list.length() - 1)
        .expect("shorter");
}

/// Full collections while the call holds a pointer it later writes through.
unsafe fn collect_then_overwrite(heap: &mut Heap, list: Sexp) {
    heap.escape(list, true);
    heap.collect(Collection::Major);
    heap.collect(Collection::Major);
    overwrite_last(heap, list);
}

/// A write through a read-only pointer, then a store through the barrier.
unsafe fn overwrite_then_store(heap: &mut Heap, list: Sexp) {
    heap.escape(list, false);
    overwrite_last(heap, list);
    let nil = heap.nil();
    heap.set_element(list, 0, nil);
}

unsafe fn overwrite_last(heap: &mut Heap, list: Sexp) {
    *(list.data() as *mut Sexp).add(list.length() as usize - 1) = heap.nil();
}

#[test]
fn a_full_collection_finds_what_a_native_call_took_from_an_old_list() {
    let calls: [(&str, NativeCall); 3] = [
        ("shorten", shorten),
        ("collect, then overwrite", collect_then_overwrite),
        ("overwrite, then store", overwrite_then_store),
    ];
    for (name, call) in calls {
        for length in [4, 4000] {
            // SAFETY: the list is preserved, and its last element is watched, not read.
            unsafe {
                let mut heap = Heap::new();
                let nil = heap.nil();
                let list = heap
                    .alloc_resizable_vector(SexpType::List, length)
                    .expect("allocated");
                heap.preserve(list);
                let last = heap.alloc_environment(nil).expect("allocated");
                heap.set_element(list, length as usize - 1, last);
                let weak = heap
                    .alloc_weak_ref(last, nil, nil, 0, false)
                    .expect("allocated");
                heap.preserve(weak);
                for _ in 0..4 {
                    heap.collect(Collection::Major);
                }
                assert!(weak.weak_key() == last);
                call(&mut heap, list);
                heap.retire_escaped();
                heap.collect(Collection::Major);
                assert!(weak.weak_key() == nil, "{name}, length {length}");
            }
        }
    }
}

#[test]
fn an_old_list_keeps_a_young_object_stored_through_a_read_only_pointer() {
    // SAFETY: the list is preserved, and holds the object from its store on.
    unsafe {
        let mut heap = Heap::new();
        heap.update_policy(|policy| policy.verify = true);
        let nil = heap.nil();
        let list = heap.alloc_vector(SexpType::List, 2).expect("allocated");
        heap.preserve(list);
        heap.collect(Collection::Major);
        heap.escape(list, false);
        let young = heap.alloc_environment(nil).expect("allocated");
        *(list.data() as *mut Sexp) = young;
        heap.retire_escaped();
        let weak = heap
            .alloc_weak_ref(young, nil, nil, 0, false)
            .expect("allocated");
        heap.preserve(weak);
        heap.collect(Collection::Minor);
        assert!(weak.weak_key() == young);
    }
}
