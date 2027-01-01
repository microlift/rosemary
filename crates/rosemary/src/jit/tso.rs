//! Total store order on AArch64 from load-acquire and store-release, which cost a fraction
//! of the barriers they replace. Barriers remain where an access has no such form: 16-byte
//! stores, which the guest may count on being atomic, and memory a loop stores to and reads back.

use iced_x86::{Code, Decoder, DecoderOptions, Instruction};
use microlift::core::tso::{Entered, order_accesses};
use microlift::core::{LiftedCode, alias::GUEST_MEMORY_ID, srcloc::SourceLocMap};
use microlift::cranelift_codegen::cursor::{Cursor, FuncCursor};
use microlift::cranelift_codegen::entity::EntitySet;
use microlift::cranelift_codegen::flowgraph::ControlFlowGraph;
use microlift::cranelift_codegen::ir::{
    AliasRegion, Block, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value,
    ValueDef, ValueLabelAssignments, types,
};

/// A loop that accesses guest memory in one block only.
#[derive(Clone, Copy)]
struct Loop {
    /// Takes the loop's arguments: that block, or the interrupt check before it.
    head: Block,
    /// Goes back to `head`.
    back: Block,
}

fn loop_of(
    func: &Function,
    cfg: &ControlFlowGraph,
    guest: AliasRegion,
    block: Block,
) -> Option<Loop> {
    let find = |head| back_edge(func, cfg, block, head).map(|back| Loop { head, back });
    find(block).or_else(|| {
        cfg.pred_iter(block)
            .map(|pred| pred.block)
            .filter(|&head| {
                !func.layout.block_insts(head).any(|inst| {
                    func.dfg.insts[inst].alias_region(&func.dfg) == Some(guest)
                        || settles(func, inst)
                })
            })
            .find_map(find)
    })
}

/// The block that goes from `block` to `head`: itself, or the single jump that Microlift may
/// put there to carry block arguments.
fn back_edge(func: &Function, cfg: &ControlFlowGraph, block: Block, head: Block) -> Option<Block> {
    cfg.succ_iter(block).find_map(|succ| {
        if succ == head {
            return Some(block);
        }
        let mut insts = func.layout.block_insts(succ);
        (insts
            .next()
            .is_some_and(|i| func.dfg.insts[i].opcode() == Opcode::Jump)
            && insts.next().is_none()
            && cfg.succ_iter(succ).next() == Some(head)
            && cfg.pred_iter(succ).count() == 1)
            .then_some(succ)
    })
}

/// The guest instruction `inst` was lifted from.
fn decode(bytes: &[u8], map: SourceLocMap, func: &Function, inst: Inst) -> Option<Instruction> {
    let ip = map.decode(func.srcloc(inst))?;
    let src = bytes.get(ip.checked_sub(map.lift_base)? as usize..)?;
    Some(Decoder::with_ip(64, src, ip, DecoderOptions::NONE).decode())
}

fn repeated_string(bytes: &[u8], map: SourceLocMap, func: &Function, ops: &[Inst]) -> Option<Code> {
    let first = *ops.first()?;
    if ops.len() > 2 || ops.iter().any(|&i| func.srcloc(i) != func.srcloc(first)) {
        return None;
    }
    let op = decode(bytes, map, func, first)?;
    op.has_rep_prefix().then(|| op.code())
}

fn is_wide_store(func: &Function, inst: Inst) -> bool {
    func.dfg.insts[inst].opcode() == Opcode::Store
        && access_type(func, inst).bytes() > types::I64.bytes()
}

/// Is a barrier behind each load of a loop cheaper than an acquire? With no store to wait
/// for it costs little, while an acquire adds a second access, or two for a vector.
fn loads_prefer_barriers(func: &Function, block: Block, ops: &[Inst]) -> bool {
    let quiet = !func.layout.block_insts(block).any(|i| settles(func, i));
    let is_load = |&i: &Inst| func.dfg.insts[i].opcode() == Opcode::Load;
    quiet
        && ops.iter().all(is_load)
        && match *ops {
            // An aligned byte needs no check.
            [only] if access_type(func, only) == types::I8 => false,
            [_] => true,
            _ => {
                let vector = |&i: &Inst| access_type(func, i).bytes() > types::I64.bytes();
                ops.iter().any(vector) || dependent_loads(func, block, ops)
            }
        }
}

/// Does the address of one of `loads` come from another?
fn dependent_loads(func: &Function, block: Block, loads: &[Inst]) -> bool {
    let mut dependent = EntitySet::<Value>::new();
    let mut loads = loads.iter().peekable();
    for inst in func.layout.block_insts(block) {
        let args = func.dfg.inst_args(inst);
        let uses_load = (args.iter()).any(|&v| dependent.contains(func.dfg.resolve_aliases(v)));
        let load = loads.next_if_eq(&&inst).is_some();
        if load && uses_load {
            return true;
        }
        if load || uses_load {
            for &value in func.dfg.inst_results(inst) {
                dependent.insert(value);
            }
        }
    }
    false
}

/// Does `inst` order every guest access around it: a guest fence or locked instruction?
fn is_ordering(func: &Function, inst: Inst) -> bool {
    let opcode = func.dfg.insts[inst].opcode();
    opcode == Opcode::Fence
        || (opcode.can_load()
            && opcode.can_store()
            && !opcode.is_call()
            && !matches!(opcode, Opcode::LoadOrdered | Opcode::StoreOrdered))
}

/// Does `inst` order what came before it, or end what is known of it as a call does? A
/// tail call does neither: what it enters relies on the loads before it.
fn settles(func: &Function, inst: Inst) -> bool {
    let opcode = func.dfg.insts[inst].opcode();
    is_ordering(func, inst) || (opcode.is_call() && !opcode.is_return())
}

/// The blocks that settle a pending load before they access guest memory. A loop that
/// never does either is left out.
fn settling_blocks(
    func: &Function,
    cfg: &ControlFlowGraph,
    guest: AliasRegion,
    blocks: &[Block],
) -> EntitySet<Block> {
    let mut settling = EntitySet::new();
    for &block in blocks.iter().rev() {
        let first = func.layout.block_insts(block).find_map(|inst| {
            let data = &func.dfg.insts[inst];
            let accesses = data.alias_region(&func.dfg) == Some(guest);
            match settles(func, inst) {
                true => Some(true),
                false => (accesses || data.opcode().is_return()).then_some(false),
            }
        });
        let settled = first.unwrap_or_else(|| {
            let mut succs = cfg.succ_iter(block).peekable();
            succs.peek().is_some() && succs.all(|succ| settling.contains(succ))
        });
        if settled {
            settling.insert(block);
        }
    }
    settling
}

/// The loads of `block` that need no order of their own: something settles them before the
/// next access. `after` says whether what follows the block does.
fn settled_loads(func: &Function, block: Block, ops: &[Inst], after: bool) -> EntitySet<Inst> {
    let mut settled = EntitySet::new();
    let mut last = None;
    let mut ops = ops.iter().peekable();
    for inst in func.layout.block_insts(block) {
        if ops.next_if_eq(&&inst).is_some() {
            last = (func.dfg.insts[inst].opcode() == Opcode::Load).then_some(inst);
        } else if settles(func, inst) {
            settled.extend(last.take());
        }
    }
    if after {
        settled.extend(last);
    }
    settled
}

fn access_type(func: &Function, inst: Inst) -> Type {
    let dfg = &func.dfg;
    let value = if dfg.insts[inst].opcode().can_store() {
        dfg.inst_args(inst)[0]
    } else {
        dfg.first_result(inst)
    };
    dfg.value_type(value)
}

/// The address an ordinary load or store accesses.
fn address(func: &Function, inst: Inst) -> (Value, i64) {
    let base = *func.dfg.inst_args(inst).last().unwrap();
    let offset = func.dfg.insts[inst].load_store_offset().unwrap();
    (func.dfg.resolve_aliases(base), offset.into())
}

/// Order the guest memory accesses of every function in `code` as x86 does.
pub(super) fn order_guest_memory(code: &mut LiftedCode, bytes: &[u8]) {
    // A link is entered with no load pending, and so is a region the host enters: see
    // `super::order_host_loads`.
    let entered = match code.entry_thunk {
        Some(_) => Entered::WithLoadsOrdered,
        None => Entered::Anywhere,
    };
    for func in std::iter::once(&mut code.func).chain(&mut code.parts) {
        order_function(func, entered, bytes, code.source_map);
    }
}

fn order_function(func: &mut Function, entered: Entered, bytes: &[u8], map: SourceLocMap) {
    let Some((guest, _)) = func
        .dfg
        .alias_regions
        .iter()
        .find(|(_, data)| data.user_id == GUEST_MEMORY_ID)
    else {
        return;
    };
    let cfg = ControlFlowGraph::with_function(func);
    let blocks: Vec<_> = func.layout.blocks().collect();
    let settling = settling_blocks(func, &cfg, guest, &blocks);
    let mut string_stores = EntitySet::new();
    for block in blocks {
        forward_stores(func, block, guest);
        let ops: Vec<Inst> = func
            .layout
            .block_insts(block)
            .filter(|&inst| {
                let data = &func.dfg.insts[inst];
                matches!(data.opcode(), Opcode::Load | Opcode::Store)
                    && data.alias_region(&func.dfg) == Some(guest)
            })
            .collect();
        let around = loop_of(func, &cfg, guest, block);
        if let Some(Loop { head, back }) = around
            && head == block
            && let Some(store) = string_store(func, &ops, bytes, map)
        {
            string_stores.insert(store);
            // Once before the loop, not every time around it.
            let mut cursor = FuncCursor::new(func);
            for pred in cfg.pred_iter(block).filter(|p| p.block != back) {
                cursor.goto_inst(pred.inst);
                cursor.ins().fence();
            }
        }
        if around.is_some_and(|around| {
            accumulates_in_memory(func, block, around, &ops)
                || loads_prefer_barriers(func, block, &ops)
        }) {
            continue;
        }
        let mut succs = cfg.succ_iter(block);
        let settled = settled_loads(func, block, &ops, succs.all(|s| settling.contains(s)));
        // A store-release of each half would let others see one without the other. Decided
        // before any store changes.
        let barrier: Vec<bool> = (ops.iter())
            .map(|&inst| is_wide_store(func, inst) && !string_stores.contains(inst))
            .collect();
        for (n, &inst) in ops.iter().enumerate() {
            let before_barrier = barrier.get(n + 1).is_some_and(|&next| next);
            if settled.contains(inst)
                || string_stores.contains(inst)
                || barrier[n]
                || !has_ordered_form(func, inst, before_barrier)
            {
                continue;
            }
            match &mut func.dfg.insts[inst] {
                InstructionData::Load { opcode, .. } => *opcode = Opcode::LoadOrdered,
                InstructionData::Store { opcode, .. } => *opcode = Opcode::StoreOrdered,
                _ => unreachable!(),
            }
        }
    }
    order_accesses(func, guest, entered, &string_stores);
}

/// Can `inst` order itself, and is that cheaper than a barrier? `before_barrier` says
/// whether the next access needs one anyway, which orders a load for nothing.
fn has_ordered_form(func: &Function, inst: Inst, before_barrier: bool) -> bool {
    let ty = access_type(func, inst);
    ty.bytes() <= types::I64.bytes() || ty.is_vector() && !before_barrier
}

/// The store of a block that is one REP MOVS or REP STOS.
///
/// Fast-string stores can reorder within one instruction (Intel SDM vol. 3, "Fast-String
/// Operation and Out-of-Order Stores"). Loads still need acquire.
fn string_store(func: &Function, ops: &[Inst], bytes: &[u8], map: SourceLocMap) -> Option<Inst> {
    let opcode = |i: Inst| func.dfg.insts[i].opcode();
    let code = repeated_string(bytes, map, func, ops)?;
    match (code, ops) {
        (
            Code::Movsb_m8_m8 | Code::Movsw_m16_m16 | Code::Movsd_m32_m32 | Code::Movsq_m64_m64,
            &[load, store],
        ) if opcode(load) == Opcode::Load && opcode(store) == Opcode::Store => Some(store),
        (
            Code::Stosb_m8_AL | Code::Stosw_m16_AX | Code::Stosd_m32_EAX | Code::Stosq_m64_RAX,
            &[store],
        ) if opcode(store) == Opcode::Store => Some(store),
        _ => None,
    }
}

/// Does each turn of a loop load what the last one stored?
///
/// No core forwards from a store-release, so such a loop would wait for every store to
/// reach the cache. An ordinary store and load behind a barrier forward.
fn accumulates_in_memory(func: &Function, block: Block, around: Loop, ops: &[Inst]) -> bool {
    let stored: Vec<_> = ops
        .iter()
        .filter(|&&i| func.dfg.insts[i].opcode() == Opcode::Store)
        .map(|&i| address(func, i))
        .collect();
    ops.iter().any(|&i| {
        let at = address(func, i);
        func.dfg.insts[i].opcode() == Opcode::Load
            && stored.contains(&at)
            && is_loop_invariant(func, block, around, at.0)
    })
}

fn is_loop_invariant(func: &Function, block: Block, around: Loop, value: Value) -> bool {
    let Loop { head, back } = around;
    let params = func.dfg.block_params(head);
    if let Some(index) = params.iter().position(|&param| param == value) {
        let jump = func.layout.last_inst(back).unwrap();
        return func.dfg.insts[jump]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .filter(|dest| dest.block(&func.dfg.value_lists) == head)
            .all(|dest| {
                dest.args(&func.dfg.value_lists)
                    .nth(index)
                    .and_then(|arg| arg.as_value())
                    .is_some_and(|arg| func.dfg.resolve_aliases(arg) == value)
            });
    }
    let defined_in = match func.dfg.value_def(value) {
        ValueDef::Result(def, _) => func.layout.inst_block(def),
        ValueDef::Param(def, _) => Some(def),
        ValueDef::Union(..) => return false,
    };
    defined_in != Some(block) && defined_in != Some(head)
}

/// Give a load the value an earlier store in its block put there, as a store buffer would.
fn forward_stores(func: &mut Function, block: Block, guest: AliasRegion) {
    // The stores since the last access that may have overwritten them, all from one base.
    let mut stores: Vec<(Value, i64, Value)> = Vec::new();
    let mut next = func.layout.first_inst(block);
    while let Some(inst) = next {
        next = func.layout.next_inst(inst);
        let data = &func.dfg.insts[inst];
        let opcode = data.opcode();
        if opcode.is_call() || opcode == Opcode::Fence {
            stores.clear();
        }
        if data.alias_region(&func.dfg) != Some(guest) || !(opcode.can_load() || opcode.can_store())
        {
            continue;
        }
        if !matches!(opcode, Opcode::Load | Opcode::Store) {
            stores.clear();
            continue;
        }
        let (base, offset) = address(func, inst);
        let ty = access_type(func, inst);
        if opcode == Opcode::Store {
            let bytes = |ty: Type| i64::from(ty.bytes());
            let end = offset + bytes(ty);
            stores.retain(|&(other, at, value)| {
                let size = bytes(func.dfg.value_type(value));
                other == base && (at + size <= offset || end <= at)
            });
            let value = func.dfg.resolve_aliases(func.dfg.inst_args(inst)[0]);
            stores.push((base, offset, value));
        } else if let Some(&(.., value)) = stores.iter().find(|&&(other, at, value)| {
            (other, at) == (base, offset) && func.dfg.value_type(value) == ty
        }) {
            replace_load(func, inst, value);
        }
    }
}

/// Use `value` for what `load` loads. Whoever looks for the loaded value by its label finds
/// `value` there.
fn replace_load(func: &mut Function, load: Inst, value: Value) {
    let loaded = func.dfg.first_result(load);
    func.layout.remove_inst(load);
    func.dfg.clear_results(load);
    func.dfg.change_to_alias(loaded, value);
    let Some(labels) = func.dfg.values_labels.as_mut() else {
        return;
    };
    if let Some(ValueLabelAssignments::Starts(moved)) = labels.remove(&loaded) {
        match labels
            .entry(value)
            .or_insert_with(|| ValueLabelAssignments::Starts(Vec::new()))
        {
            ValueLabelAssignments::Starts(starts) => starts.extend(moved),
            ValueLabelAssignments::Alias { .. } => {}
        }
    }
}
