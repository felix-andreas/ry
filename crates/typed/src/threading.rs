//! Jump threading: a branch whose condition follows from a constant that an earlier block assigns
//! jumps straight to the side it takes. In
//!
//! ```r
//! region <- if (k == 0) :North else if (k == 1) :South else :West
//! net <- if (loyal) net * 0.95 else net
//! match (region) { :North => 0.2, :South => 0.1, :West => 0.05 }
//! ```
//!
//! each arm of the `if` chain assigns a tag that is one shape, so the `match` tests nothing on the
//! path from that arm: the arm jumps to a copy of the blocks between it and the `match`, and the
//! copy jumps to the `match` arm. The blocks in between are copied once per constant, including
//! the branches on `loyal` that the constant does not decide.
//!
//! The IR's locals are variables, so a copy of a block runs the same instructions on the same
//! locals and needs no renaming, and a copy may jump back into the original blocks wherever the
//! constant stops mattering: every block computes the same thing whichever way it is entered.
//!
//! The values followed are whole numbers: a constant `I64`, integer, logical or shape, a copy of
//! one, and an equality test, comparison, negation or truth test of known values. Everything else
//! an instruction assigns is unknown. A copy is made only of blocks on a path from the constant to
//! a branch it decides, never of a loop header (so a loop is never unrolled) or of a block that
//! calls a function, and only up to [`MAX_COPIED`] instructions per constant and as many as
//! the function has in all. A known value is forgotten where nothing reads it any more, which
//! ends most explorations within a block or two, and [`MAX_VISITED`] bounds the rest. Blocks no
//! path reaches any longer are emptied, so later passes neither compile them nor count their
//! assignments.

use {
    crate::{
        ir::{Block, BlockId, Compare, Constant, Function, Inst, Item, Local, Op, Terminator},
        ownership::{Bits, liveness},
    },
    rustc_hash::FxHashMap,
    smallvec::SmallVec,
    std::collections::hash_map::Entry,
};

/// The most instructions copied for one constant, not counting copies between variables
/// ([`weight`]): about a small inlined function's body.
const MAX_COPIED: usize = 96;

/// How many blocks one exploration may visit before it gives up: what it looks at, not what it
/// copies, so a constant that matters nowhere costs little.
const MAX_VISITED: usize = 64;

/// Threads every branch of `function` that a constant decides.
pub fn thread(function: &mut Function) {
    let branches = function
        .blocks
        .iter()
        .any(|block| matches!(block.terminator, Terminator::Branch { .. }));
    if !branches {
        return;
    }
    let relevant = relevant_locals(function);
    let headers = loop_headers(function);
    let live_in = liveness(function, &relevant);
    let size: usize = function.blocks.iter().map(weight).sum();
    // Threading at most doubles the code the backend compiles.
    let mut budget = size;
    let original = function.blocks.clone();
    let reached = reachable(function);
    let mut changed = false;
    for seed in reached.iter() {
        let mut known = Known::new();
        for inst in &original[seed].insts {
            known.run(inst, &relevant);
        }
        if let Terminator::Branch {
            condition,
            then,
            otherwise,
        } = original[seed].terminator
            && let Some(value) = known.get(condition)
        {
            function.blocks[seed].terminator =
                Terminator::Jump(if value != 0 { then } else { otherwise });
            changed = true;
        }
        let successors = function.blocks[seed].terminator.successors();
        let mut live = Bits::new(function.locals.len());
        for successor in &successors {
            live.union(&live_in[successor.0 as usize]);
        }
        known.keep_live(&live);
        if known.values.is_empty() {
            continue;
        }
        let Some(plan) = explore(
            &original,
            &headers,
            &relevant,
            &live_in,
            &known,
            seed,
            &successors,
        ) else {
            continue;
        };
        if plan.copied > budget {
            continue;
        }
        budget -= plan.copied;
        apply(function, &original, seed, &plan);
        changed = true;
    }
    if changed {
        empty_unreachable(function);
    }
}

/// The copies one constant needs: each node is a block entered with known values, and
/// `targets` says where each copy's terminator goes.
struct Plan {
    nodes: Vec<Node>,
    /// The successors of the seed block, as nodes or original blocks.
    seed_targets: SmallVec<[Target; 2]>,
    copied: usize,
}

struct Node {
    block: usize,
    /// The copy's successors: the side a decided branch takes, or both sides.
    targets: SmallVec<[Target; 2]>,
    decided: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Original(usize),
    Copy(usize),
}

/// The values of relevant locals known at a point, sorted by local.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Known {
    values: SmallVec<[(Local, i64); 4]>,
}

impl Known {
    fn new() -> Known {
        Known {
            values: SmallVec::new(),
        }
    }

    /// Forgets the values of the locals `live` leaves out: nothing reads them any more.
    fn keep_live(&mut self, live: &Bits) {
        self.values
            .retain(|(local, _)| live.contains(local.0 as usize));
    }

    fn get(&self, local: Local) -> Option<i64> {
        self.values
            .binary_search_by_key(&local, |&(known, _)| known)
            .ok()
            .map(|index| self.values[index].1)
    }

    fn set(&mut self, local: Local, value: Option<i64>) {
        match (
            self.values
                .binary_search_by_key(&local, |&(known, _)| known),
            value,
        ) {
            (Ok(index), Some(value)) => self.values[index].1 = value,
            (Ok(index), None) => {
                self.values.remove(index);
            }
            (Err(index), Some(value)) => self.values.insert(index, (local, value)),
            (Err(_), None) => {}
        }
    }

    /// Runs one instruction: what it assigns becomes unknown unless it follows from known
    /// values.
    fn run(&mut self, inst: &Inst, relevant: &Bits) {
        let value = match inst.dest {
            Some(dest) if relevant.contains(dest.0 as usize) => self.evaluate(&inst.op),
            _ => None,
        };
        for local in inst.assigned() {
            self.set(local, None);
        }
        if let Some(dest) = inst.dest {
            self.set(dest, value);
        }
    }

    fn evaluate(&self, op: &Op) -> Option<i64> {
        let not_na = |value: i64| (value != i64::from(i32::MIN)).then_some(value);
        match *op {
            Op::Const(Constant::I64(value)) => Some(value),
            Op::Const(Constant::Int(value) | Constant::Lgl(value)) => not_na(i64::from(value)),
            Op::Const(Constant::Shape(shape)) => Some(i64::from(shape)),
            Op::Copy(source) => self.get(source),
            Op::Same(left, right) => Some(i64::from(self.get(left)? == self.get(right)?)),
            Op::Compare(compare, Item::I64 | Item::Int | Item::Lgl, left, right) => {
                let (left, right) = (self.get(left)?, self.get(right)?);
                Some(i64::from(match compare {
                    Compare::Eq => left == right,
                    Compare::Ne => left != right,
                    Compare::Lt => left < right,
                    Compare::Le => left <= right,
                    Compare::Gt => left > right,
                    Compare::Ge => left >= right,
                }))
            }
            // Known logicals are never `NA`, so negation flips the low bit as the backend
            // does, and the truth test passes without failing.
            Op::Not(source) => Some(self.get(source)? ^ 1),
            Op::Truth(source) => Some(i64::from(self.get(source)? != 0)),
            _ => None,
        }
    }
}

/// The locals a branch decision can follow from: the branch conditions, and the operands of
/// the copies, tests and comparisons that assign one of them.
fn relevant_locals(function: &Function) -> Bits {
    let mut locals = Bits::new(function.locals.len());
    for block in &function.blocks {
        if let Terminator::Branch { condition, .. } = block.terminator {
            locals.insert(condition.0 as usize);
        }
    }
    loop {
        let mut grew = false;
        for block in &function.blocks {
            for inst in &block.insts {
                let Some(dest) = inst.dest else { continue };
                if !locals.contains(dest.0 as usize) {
                    continue;
                }
                let operands: SmallVec<[Local; 2]> = match inst.op {
                    Op::Copy(source) | Op::Not(source) | Op::Truth(source) => {
                        SmallVec::from_slice(&[source])
                    }
                    Op::Same(left, right)
                    | Op::Compare(_, Item::I64 | Item::Int | Item::Lgl, left, right) => {
                        SmallVec::from_slice(&[left, right])
                    }
                    _ => SmallVec::new(),
                };
                for operand in operands {
                    if !locals.contains(operand.0 as usize) {
                        locals.insert(operand.0 as usize);
                        grew = true;
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }
    locals
}

/// Follows the values `known` at the end of `seed` forward, and plans copies of the blocks on
/// the paths that reach a branch they decide. `None` when no branch is decided or a limit is hit.
fn explore(
    blocks: &[Block],
    headers: &Bits,
    relevant: &Bits,
    live_in: &[Bits],
    known: &Known,
    seed: usize,
    successors: &[BlockId],
) -> Option<Plan> {
    let mut nodes: Vec<Node> = Vec::new();
    let mut states: Vec<Known> = Vec::new();
    let mut index: FxHashMap<(usize, Known), usize> = FxHashMap::default();
    let mut pending: Vec<usize> = Vec::new();
    let mut enter = |block: usize,
                     state: &Known,
                     nodes: &mut Vec<Node>,
                     states: &mut Vec<Known>,
                     pending: &mut Vec<usize>|
     -> Target {
        let mut state = state.clone();
        state.keep_live(&live_in[block]);
        if state.values.is_empty()
            || headers.contains(block)
            || block == seed
            || calls(&blocks[block])
        {
            return Target::Original(block);
        }
        let entry = match index.entry((block, state)) {
            Entry::Occupied(entry) => return Target::Copy(*entry.get()),
            Entry::Vacant(entry) => entry,
        };
        let node = nodes.len();
        nodes.push(Node {
            block,
            targets: SmallVec::new(),
            decided: false,
        });
        states.push(entry.key().1.clone());
        entry.insert(node);
        pending.push(node);
        Target::Copy(node)
    };

    let seed_targets: SmallVec<[Target; 2]> = successors
        .iter()
        .map(|successor| {
            enter(
                successor.0 as usize,
                known,
                &mut nodes,
                &mut states,
                &mut pending,
            )
        })
        .collect();
    while let Some(node) = pending.pop() {
        if nodes.len() > MAX_VISITED {
            return None;
        }
        let block = &blocks[nodes[node].block];
        let mut state = states[node].clone();
        for inst in &block.insts {
            state.run(inst, relevant);
        }
        let (successors, decided): (SmallVec<[BlockId; 2]>, bool) = match block.terminator {
            Terminator::Branch {
                condition,
                then,
                otherwise,
            } => match state.get(condition) {
                Some(value) => (
                    SmallVec::from_slice(&[if value != 0 { then } else { otherwise }]),
                    true,
                ),
                None => (SmallVec::from_slice(&[then, otherwise]), false),
            },
            ref terminator => (terminator.successors(), false),
        };
        let targets = successors
            .iter()
            .map(|successor| {
                enter(
                    successor.0 as usize,
                    &state,
                    &mut nodes,
                    &mut states,
                    &mut pending,
                )
            })
            .collect();
        nodes[node].targets = targets;
        nodes[node].decided = decided;
    }

    // Keep the nodes that lead to a decided branch; the others jump back to the originals.
    let mut useful = vec![false; nodes.len()];
    loop {
        let mut grew = false;
        for (number, node) in nodes.iter().enumerate() {
            if useful[number] {
                continue;
            }
            let leads = node.decided
                || node
                    .targets
                    .iter()
                    .any(|target| matches!(*target, Target::Copy(next) if useful[next]));
            if leads {
                useful[number] = true;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    if !useful.iter().any(|&kept| kept) {
        return None;
    }
    // Renumber the kept nodes densely and send every edge into a dropped node to its block.
    let blocks_of: Vec<usize> = nodes.iter().map(|node| node.block).collect();
    let mut renumbered = vec![usize::MAX; nodes.len()];
    let mut kept = Vec::new();
    for (number, node) in nodes.into_iter().enumerate() {
        if useful[number] {
            renumbered[number] = kept.len();
            kept.push(node);
        }
    }
    let remap = |target: Target| match target {
        Target::Copy(node) if renumbered[node] != usize::MAX => Target::Copy(renumbered[node]),
        Target::Copy(node) => Target::Original(blocks_of[node]),
        original => original,
    };
    for node in &mut kept {
        for target in &mut node.targets {
            *target = remap(*target);
        }
    }
    let seed_targets = seed_targets.into_iter().map(remap).collect();
    let copied = kept.iter().map(|node| weight(&blocks[node.block])).sum();
    if copied > MAX_COPIED {
        return None;
    }
    Some(Plan {
        nodes: kept,
        seed_targets,
        copied,
    })
}

/// The instructions of `block` that become machine code: a copy between variables becomes
/// none once Cranelift builds the SSA form, and the jump counts as one, so a block of copies
/// is never free.
fn weight(block: &Block) -> usize {
    1 + block
        .insts
        .iter()
        .filter(|inst| !matches!(inst.op, Op::Copy(_)))
        .count()
}

fn calls(block: &Block) -> bool {
    block
        .insts
        .iter()
        .any(|inst| matches!(inst.op, Op::CallR(..) | Op::CallTyped(..)))
}

/// Appends the plan's copies to `function` and points the seed at them.
fn apply(function: &mut Function, original: &[Block], seed: usize, plan: &Plan) {
    let first = function.blocks.len();
    let resolve = |target: Target| match target {
        Target::Original(block) => BlockId(block as u32),
        Target::Copy(node) => BlockId((first + node) as u32),
    };
    for node in &plan.nodes {
        let source = &original[node.block];
        let terminator = match (&source.terminator, node.targets.as_slice()) {
            (Terminator::Branch { .. }, [target]) if node.decided => {
                Terminator::Jump(resolve(*target))
            }
            (Terminator::Branch { condition, .. }, [then, otherwise]) => Terminator::Branch {
                condition: *condition,
                then: resolve(*then),
                otherwise: resolve(*otherwise),
            },
            (Terminator::Jump(_), [target]) => Terminator::Jump(resolve(*target)),
            (terminator, _) => terminator.clone(),
        };
        function.blocks.push(Block {
            insts: source.insts.clone(),
            terminator,
        });
    }
    let targets = &plan.seed_targets;
    function.blocks[seed].terminator = match (&function.blocks[seed].terminator, targets.as_slice())
    {
        (Terminator::Jump(_), [target]) => Terminator::Jump(resolve(*target)),
        (Terminator::Branch { condition, .. }, [then, otherwise]) => Terminator::Branch {
            condition: *condition,
            then: resolve(*then),
            otherwise: resolve(*otherwise),
        },
        (terminator, _) => terminator.clone(),
    };
}

/// The blocks a back edge of a depth-first walk from the entry enters: every cycle passes
/// through one, so a copy that stops at them never copies a loop.
fn loop_headers(function: &Function) -> Bits {
    let count = function.blocks.len();
    let mut headers = Bits::new(count);
    let (mut entered, mut finished) = (Bits::new(count), Bits::new(count));
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    entered.insert(0);
    while let Some(&mut (block, ref mut next)) = stack.last_mut() {
        let successors = function.blocks[block].terminator.successors();
        if let Some(&successor) = successors.get(*next) {
            *next += 1;
            let successor = successor.0 as usize;
            if !entered.contains(successor) {
                entered.insert(successor);
                stack.push((successor, 0));
            } else if !finished.contains(successor) {
                headers.insert(successor);
            }
        } else {
            finished.insert(block);
            stack.pop();
        }
    }
    headers
}

/// Empties every block no path from the entry reaches, keeping the numbering.
fn empty_unreachable(function: &mut Function) {
    let reached = reachable(function);
    for (number, block) in function.blocks.iter_mut().enumerate() {
        if !reached.contains(number) {
            block.insts.clear();
            block.terminator = Terminator::Fail;
        }
    }
}

fn reachable(function: &Function) -> Bits {
    let mut reached = Bits::new(function.blocks.len());
    let mut stack = vec![0usize];
    reached.insert(0);
    while let Some(block) = stack.pop() {
        for successor in function.blocks[block].terminator.successors() {
            let successor = successor.0 as usize;
            if !reached.contains(successor) {
                reached.insert(successor);
                stack.push(successor);
            }
        }
    }
    reached
}
