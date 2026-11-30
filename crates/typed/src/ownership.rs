//! Reference counting for the typed IR, in the style of Perceus: every counted local owns its
//! reference, an instruction takes ownership of an operand that dies at it when it can use one
//! (to reuse a unique buffer in place, or to move it), and a local that dies anywhere else is
//! dropped right there.
//!
//! Liveness decides all of it. An operand dies at an instruction when no later read sees its
//! current value. A branch whose successors need different locals gets an edge block that drops
//! the ones the taken side no longer reads. A failing instruction drops every counted local live
//! across it, so a call that gives up leaves nothing allocated behind.
//!
//! Parameters borrow their caller's references: they are never dropped and never moved, and an
//! instruction that would consume one copies it instead. A parameter the function consumes, when
//! the function calls itself, owns its reference instead (`Function::owned`), as in Lean 4's
//! borrow inference: a self call hands the argument over, moving one that dies at the call, so a
//! recursion that grows a record's list passes the list down without copying it. Such a
//! parameter is counted like any other local.
//!
//! A local that copies another, or reads an item out of a list, borrows the same way when the
//! owner it came from keeps its value wherever the local is read (`borrowed`), so reading a
//! nested list in a loop counts nothing.

use {
    crate::{
        ir::{Block, BlockId, Function, Inst, Local, Op, Terminator, Type},
        lower::SELF,
    },
    smallvec::SmallVec,
};

/// Inserts every count operation `function` needs and fills in each instruction's moves and
/// failure drops.
pub fn insert(function: &mut Function) {
    own_consumed_params(function);
    retarget_self_updates(function);
    let locals = function.locals.len();
    let mut counted = {
        let mut counted = Bits::new(locals);
        for (index, ty) in function.locals.iter().enumerate() {
            let local = Local(index as u32);
            if ty.is_counted() && (function.owns(local) || !function.is_param(local)) {
                counted.insert(index);
            }
        }
        counted
    };
    let mut live_in = liveness(function, &counted);
    let dead_params: SmallVec<[Local; 4]> = (0..function.params)
        .map(|param| Local(param as u32))
        .filter(|&param| function.owns(param) && !live_in[0].contains(param.0 as usize))
        .collect();
    // A local's liveness depends only on its own reads and writes, so leaving the borrowed
    // locals out of the counted ones needs no second analysis.
    let borrowed = borrowed(function, &counted, &live_in);
    counted.subtract(&borrowed);
    for live in &mut live_in {
        live.subtract(&borrowed);
    }
    let counted = counted;
    let owned = function.owned;
    for inst in function
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.insts)
    {
        inst.borrows = inst
            .dest
            .is_some_and(|dest| borrowed.contains(dest.0 as usize));
    }
    take_unread_fields(function, &live_in, &counted);
    let blocks = function.blocks.len();
    for index in 0..blocks {
        let mut live = live_out(function, &live_in, index, &counted);
        let block = &mut function.blocks[index];
        let old = std::mem::take(&mut block.insts);
        let mut rewritten: Vec<Inst> = Vec::with_capacity(old.len() + 4);
        for mut inst in old.into_iter().rev() {
            let operands = inst.op.operands();
            let mut drops: SmallVec<[Local; 4]> = SmallVec::new();
            if let Some(dest) = inst.dest
                && counted.contains(dest.0 as usize)
                && !live.contains(dest.0 as usize)
            {
                drops.push(dest);
            }
            let mut fail_drops: SmallVec<[Local; 4]> = SmallVec::new();
            if inst.op.can_fail() {
                for local in live.iter() {
                    if Some(Local(local as u32)) != inst.dest {
                        fail_drops.push(Local(local as u32));
                    }
                }
            }
            for (position, &operand) in operands.iter().enumerate() {
                let index = operand.0 as usize;
                if !counted.contains(index) || operands[..position].contains(&operand) {
                    continue;
                }
                let dies = !live.contains(index) || inst.dest == Some(operand);
                if !dies {
                    continue;
                }
                let once = operands.iter().filter(|&&other| other == operand).count() == 1;
                // A borrowing destination owns nothing, so its source is dropped, not moved.
                if once && consumes(owned, &inst.op, position) && !inst.borrows {
                    inst.moves |= 1 << position;
                    // An inline instruction that fails after taking an operand drops it on its
                    // failure path; a runtime function consumes it either way.
                    if matches!(inst.op, Op::Set(..)) {
                        fail_drops.push(operand);
                    }
                } else {
                    drops.push(operand);
                    fail_drops.push(operand);
                }
            }
            if let Some(dest) = inst.dest {
                live.remove(dest.0 as usize);
            }
            for &operand in &operands {
                if counted.contains(operand.0 as usize) {
                    live.insert(operand.0 as usize);
                }
            }
            inst.fail_drops = fail_drops;
            for &drop in drops.iter().rev() {
                rewritten.push(Inst::new(None, Op::Drop(drop)));
            }
            rewritten.push(inst);
        }
        rewritten.reverse();
        function.blocks[index].insts = rewritten;
    }
    split_branch_edges(function, &live_in, &counted);
    drop_on_entry(function, &dead_params);
}

/// Whether `op` takes ownership of its operand at `position` when that operand dies there: a
/// self call takes the arguments of the parameters in `owned`.
fn consumes(owned: u64, op: &Op, position: usize) -> bool {
    // `Inst::moves` has a bit for each of the first eight operands, so a later one is copied.
    position < 8
        && match op {
            Op::CallTyped(SELF, ..) => owned >> position & 1 == 1,
            _ => op.can_consume(position),
        }
}

/// Adds to [`Function::owned`] each counted parameter that a function calling itself consumes:
/// the parameter, a copy of it, or a list, record or tag read out of it as a field reaches an
/// operand that an instruction takes, or an argument of a parameter that owns. Only a self call
/// can hand an argument over, so a function that never calls itself keeps borrowing, and the
/// fixed point lets a parameter passed down unchanged own as the one it is passed to does.
fn own_consumed_params(function: &mut Function) {
    if !function.calls_itself() {
        return;
    }
    loop {
        let mut changed = false;
        for param in 0..function.params.min(64) {
            if function.owned >> param & 1 == 0
                && function.locals[param].is_counted()
                && consumed(function, param)
            {
                function.owned |= 1 << param;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Whether the value of parameter `param`, or a counted value read out of it, reaches an operand
/// an instruction takes (see [`own_consumed_params`]).
fn consumed(function: &Function, param: usize) -> bool {
    let insts = || function.blocks.iter().flat_map(|block| &block.insts);
    let mut holds = Bits::new(function.locals.len());
    holds.insert(param);
    loop {
        let mut changed = false;
        for inst in insts() {
            let Some(dest) = inst.dest else { continue };
            let reached = match inst.op {
                Op::Copy(source) => holds.contains(source.0 as usize),
                Op::Field(source, ..) => {
                    holds.contains(source.0 as usize) && function.ty(dest).is_object()
                }
                _ => false,
            };
            if reached && !holds.contains(dest.0 as usize) {
                holds.insert(dest.0 as usize);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    insts().any(|inst| {
        !matches!(inst.op, Op::Copy(_))
            && inst
                .op
                .operands()
                .iter()
                .enumerate()
                .any(|(position, operand)| {
                    holds.contains(operand.0 as usize)
                        && consumes(function.owned, &inst.op, position)
                })
    })
}

/// Drops `params`, which own their references but which no instruction reads, in a new entry
/// block.
fn drop_on_entry(function: &mut Function, params: &[Local]) {
    if params.is_empty() {
        return;
    }
    let moved = BlockId(function.blocks.len() as u32);
    let mut entry = Block {
        insts: params
            .iter()
            .map(|&param| Inst::new(None, Op::Drop(param)))
            .collect(),
        terminator: Terminator::Jump(moved),
    };
    std::mem::swap(&mut function.blocks[0], &mut entry);
    function.blocks.push(entry);
    let retarget = |target: &mut BlockId| {
        if *target == BlockId(0) {
            *target = moved;
        }
    };
    for block in &mut function.blocks {
        match &mut block.terminator {
            Terminator::Jump(target) => retarget(target),
            Terminator::Branch {
                then, otherwise, ..
            } => {
                retarget(then);
                retarget(otherwise);
            }
            Terminator::Return(_) | Terminator::Fail => {}
        }
    }
}

/// Gives an instruction that writes a counted local it also reads, without taking it, a fresh
/// destination copied into the local afterwards. The old value then dies at the instruction and
/// is dropped after it, before the copy overwrites the local, instead of being lost.
fn retarget_self_updates(function: &mut Function) {
    for index in 0..function.blocks.len() {
        let old = std::mem::take(&mut function.blocks[index].insts);
        let mut rewritten = Vec::with_capacity(old.len());
        for mut inst in old {
            let Some(dest) = inst.dest else {
                rewritten.push(inst);
                continue;
            };
            let operands = inst.op.operands();
            let reads = operands.iter().filter(|&&operand| operand == dest).count();
            let consumable = operands
                .iter()
                .position(|&operand| operand == dest)
                .is_some_and(|position| consumes(function.owned, &inst.op, position));
            if !function.ty(dest).is_counted() || reads == 0 || (reads == 1 && consumable) {
                rewritten.push(inst);
                continue;
            }
            function.locals.push(function.ty(dest));
            let fresh = Local(function.locals.len() as u32 - 1);
            inst.dest = Some(fresh);
            rewritten.push(inst);
            rewritten.push(Inst::new(Some(dest), Op::Copy(fresh)));
        }
        function.blocks[index].insts = rewritten;
    }
}

/// The counted locals that borrow their value instead of owning a reference: each is assigned
/// once, by a copy of another local or a read of a list's item, and the owner at the root of that
/// chain (a counted local or a borrowed parameter) holds the value, live and not assigned,
/// wherever the local is live or read. The owner then keeps the value alive and unchanged, since
/// only an instruction that takes the owner, which it cannot while the owner is live, changes a
/// value in place. `Op::Take` is the exception, as it empties a field of a live box whose count is
/// one, so an owner that is a box lends nothing. A borrowed local is never dropped, and an
/// instruction that would take it copies it, as for a parameter. A returned local stays counted,
/// because a return hands over a reference.
fn borrowed(function: &Function, counted: &Bits, live_in: &[Bits]) -> Bits {
    let locals = function.locals.len();
    let mut defs = vec![0u8; locals];
    let mut sources: Vec<Option<Local>> = vec![None; locals];
    let mut returned = Bits::new(locals);
    for block in &function.blocks {
        for inst in &block.insts {
            for dest in inst.assigned() {
                defs[dest.0 as usize] = defs[dest.0 as usize].saturating_add(1);
            }
            if let (Some(dest), Op::Copy(source) | Op::ItemAt(source, _) | Op::Get(source, _)) =
                (inst.dest, &inst.op)
                && *source != dest
            {
                sources[dest.0 as usize] = Some(*source);
            }
        }
        if let Terminator::Return(value) = block.terminator {
            returned.insert(value.0 as usize);
        }
    }
    let mut candidates = Bits::new(locals);
    for index in counted.iter() {
        // An owned parameter also holds the reference its caller handed over on entry.
        if defs[index] == 1
            && sources[index].is_some()
            && !returned.contains(index)
            && !function.is_param(Local(index as u32))
        {
            candidates.insert(index);
        }
    }
    let borrowing_param =
        |local: usize| function.is_param(Local(local as u32)) && !counted.contains(local);
    loop {
        // The owner at the root of each candidate's chain, or `None` when the chain loops or its
        // root cannot lend.
        let anchors: Vec<Option<usize>> = (0..locals)
            .map(|index| {
                if !candidates.contains(index) {
                    return None;
                }
                let mut local = index;
                for _ in 0..locals {
                    local = sources[local]?.0 as usize;
                    if !candidates.contains(local) {
                        let boxed = counted.contains(local)
                            && matches!(function.locals[local], Type::Record(_) | Type::Tag(_));
                        let lends = (counted.contains(local) && !boxed) || borrowing_param(local);
                        return lends.then_some(local);
                    }
                }
                None
            })
            .collect();
        let held = |anchor: usize, live: &Bits| borrowing_param(anchor) || live.contains(anchor);
        let mut rejected = Bits::new(locals);
        for index in candidates.iter() {
            if anchors[index].is_none() {
                rejected.insert(index);
            }
        }
        for (index, block) in function.blocks.iter().enumerate() {
            let mut live = live_out(function, live_in, index, counted);
            for inst in block.insts.iter().rev() {
                let operands = inst.op.operands();
                let assigned = inst.assigned();
                let reading =
                    |local: usize| live.contains(local) || operands.contains(&Local(local as u32));
                for candidate in candidates.iter().filter(|&local| reading(local)) {
                    let Some(anchor) = anchors[candidate] else {
                        continue;
                    };
                    if !held(anchor, &live) || assigned.contains(&Local(anchor as u32)) {
                        rejected.insert(candidate);
                    }
                }
                for dest in assigned {
                    live.remove(dest.0 as usize);
                }
                for operand in operands {
                    if counted.contains(operand.0 as usize) {
                        live.insert(operand.0 as usize);
                    }
                }
            }
            for candidate in candidates
                .iter()
                .filter(|&local| live_in[index].contains(local))
            {
                if anchors[candidate].is_some_and(|anchor| !held(anchor, &live_in[index])) {
                    rejected.insert(candidate);
                }
            }
        }
        if !rejected.intersects(&candidates) {
            return candidates;
        }
        // A failure is final only when no link of the chain failed too: rejecting a link makes
        // it the owner of the locals below it, which may then hold.
        let mut settled = Bits::new(locals);
        for index in rejected.iter() {
            // A chain that loops has no owner, whatever its links do.
            let mut link_failed = false;
            let mut local = index;
            while anchors[index].is_some()
                && let Some(source) =
                    sources[local].filter(|source| candidates.contains(source.0 as usize))
            {
                local = source.0 as usize;
                if rejected.contains(local) {
                    link_failed = true;
                    break;
                }
            }
            if !link_failed {
                settled.insert(index);
            }
        }
        candidates.subtract(&settled);
    }
}

/// Turns a field read into [`Op::Take`] when no later read of the box sees that field: the rest
/// of the block reads the box only for other fields until it overwrites the box, or ends with the
/// box dead. A uniquely held box then gives the field up instead of sharing it, so updating a
/// record's list, `(..r, items = List.append(r$items, x), label = r$label)`, appends in place
/// although the old box is read again afterwards.
fn take_unread_fields(function: &mut Function, live_in: &[Bits], counted: &Bits) {
    for index in 0..function.blocks.len() {
        let live = live_out(function, live_in, index, counted);
        let Function { blocks, locals, .. } = &mut *function;
        let block = &mut blocks[index];
        for position in 0..block.insts.len() {
            let inst = &block.insts[position];
            let (Op::Field(boxed, shape, field), Some(dest)) = (&inst.op, inst.dest) else {
                continue;
            };
            let (boxed, shape, field) = (*boxed, *shape, *field);
            if !counted.contains(boxed.0 as usize)
                || dest == boxed
                || !locals[dest.0 as usize].is_object()
            {
                continue;
            }
            let mut unread = !live.contains(boxed.0 as usize);
            for later in &block.insts[position + 1..] {
                let other_field = matches!(later.op,
                    Op::Field(source, _, read) | Op::Take(source, _, read)
                        if source == boxed && read != field);
                if !other_field && later.op.operands().contains(&boxed) {
                    unread = false;
                    break;
                }
                if later.dest == Some(boxed) {
                    unread = true;
                    break;
                }
            }
            if unread {
                block.insts[position].op = Op::Take(boxed, shape, field);
            }
        }
    }
}

/// The locals of `counted` live into each block.
pub(crate) fn liveness(function: &Function, counted: &Bits) -> Vec<Bits> {
    let locals = function.locals.len();
    let blocks = function.blocks.len();
    let mut uses = vec![Bits::new(locals); blocks];
    let mut defs = vec![Bits::new(locals); blocks];
    for (index, block) in function.blocks.iter().enumerate() {
        let (block_uses, block_defs) = (&mut uses[index], &mut defs[index]);
        for inst in &block.insts {
            for operand in inst.op.operands() {
                let local = operand.0 as usize;
                if counted.contains(local) && !block_defs.contains(local) {
                    block_uses.insert(local);
                }
            }
            for dest in inst.assigned() {
                block_defs.insert(dest.0 as usize);
            }
        }
        if let Terminator::Return(value)
        | Terminator::Branch {
            condition: value, ..
        } = block.terminator
        {
            let local = value.0 as usize;
            if counted.contains(local) && !block_defs.contains(local) {
                block_uses.insert(local);
            }
        }
    }
    let mut live_in = vec![Bits::new(locals); blocks];
    let mut changed = true;
    while changed {
        changed = false;
        for index in (0..blocks).rev() {
            let mut live = Bits::new(locals);
            for successor in function.blocks[index].terminator.successors() {
                live.union(&live_in[successor.0 as usize]);
            }
            live.subtract(&defs[index]);
            live.union(&uses[index]);
            if live != live_in[index] {
                live_in[index] = live;
                changed = true;
            }
        }
    }
    live_in
}

fn live_out(function: &Function, live_in: &[Bits], index: usize, counted: &Bits) -> Bits {
    let mut live = Bits::new(function.locals.len());
    for successor in function.blocks[index].terminator.successors() {
        live.union(&live_in[successor.0 as usize]);
    }
    if let Terminator::Return(value) = function.blocks[index].terminator
        && counted.contains(value.0 as usize)
    {
        live.insert(value.0 as usize);
    }
    live
}

/// Gives each branch edge whose target reads fewer locals than the other side a block that drops
/// the difference.
fn split_branch_edges(function: &mut Function, live_in: &[Bits], counted: &Bits) {
    let blocks = function.blocks.len();
    for index in 0..blocks {
        let Terminator::Branch {
            condition,
            then,
            otherwise,
        } = function.blocks[index].terminator
        else {
            continue;
        };
        let mut out = live_in[then.0 as usize].clone();
        out.union(&live_in[otherwise.0 as usize]);
        let edge = |target: BlockId, function: &mut Function| -> BlockId {
            let mut dead = out.clone();
            dead.subtract(&live_in[target.0 as usize]);
            let drops: Vec<Inst> = dead
                .iter()
                .filter(|&local| counted.contains(local))
                .map(|local| Inst::new(None, Op::Drop(Local(local as u32))))
                .collect();
            if drops.is_empty() {
                return target;
            }
            function.blocks.push(Block {
                insts: drops,
                terminator: Terminator::Jump(target),
            });
            BlockId(function.blocks.len() as u32 - 1)
        };
        let then = edge(then, function);
        let otherwise = edge(otherwise, function);
        function.blocks[index].terminator = Terminator::Branch {
            condition,
            then,
            otherwise,
        };
    }
}

/// A set of local indices.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Bits(SmallVec<[u64; 2]>);

impl Bits {
    pub fn new(size: usize) -> Bits {
        Bits(SmallVec::from_elem(0, size.div_ceil(64)))
    }

    pub fn insert(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    pub fn remove(&mut self, index: usize) {
        self.0[index / 64] &= !(1 << (index % 64));
    }

    pub fn contains(&self, index: usize) -> bool {
        self.0
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    pub fn intersects(&self, other: &Bits) -> bool {
        self.0
            .iter()
            .zip(&other.0)
            .any(|(word, other)| word & other != 0)
    }

    /// Whether every index in `other` is in this set.
    pub fn covers(&self, other: &Bits) -> bool {
        self.0
            .iter()
            .zip(&other.0)
            .all(|(word, other)| other & !word == 0)
    }

    pub fn union(&mut self, other: &Bits) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word |= other;
        }
    }

    fn subtract(&mut self, other: &Bits) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word &= !other;
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(index, &word)| {
            let mut word = word;
            std::iter::from_fn(move || {
                if word == 0 {
                    return None;
                }
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                Some(index * 64 + bit)
            })
        })
    }
}
