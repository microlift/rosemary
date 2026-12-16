//! Use acquire loads and release stores in tight AArch64 loops. A guard on
//! every access outside loops costs more in compilation than it saves.

use iced_x86::{Code, Decoder, DecoderOptions};
use microlift::core::{alias::GUEST_MEMORY_ID, srcloc::SourceLocMap};
use microlift::cranelift_codegen::cursor::{Cursor, FuncCursor};
use microlift::cranelift_codegen::entity::{EntityRef, EntitySet};
use microlift::cranelift_codegen::flowgraph::ControlFlowGraph;
use microlift::cranelift_codegen::ir::{
    Block, Endianness, Function, Inst, InstBuilder, MemFlagsData, Opcode, Type, Value, types,
};

// Microlift may put a single jump on a back edge to carry block arguments.
fn back_edge(func: &Function, cfg: &ControlFlowGraph, block: Block) -> Option<Block> {
    cfg.succ_iter(block).find(|&succ| {
        if succ == block {
            return true;
        }
        let mut insts = func.layout.block_insts(succ);
        insts
            .next()
            .is_some_and(|i| func.dfg.insts[i].opcode() == Opcode::Jump)
            && insts.next().is_none()
            && cfg.succ_iter(succ).next() == Some(block)
            && cfg.pred_iter(succ).count() == 1
    })
}

fn repeated_string(bytes: &[u8], map: SourceLocMap, func: &Function, ops: &[Inst]) -> Option<Code> {
    let loc = func.srcloc(ops[0]);
    if ops.len() > 2 || ops.iter().any(|&i| func.srcloc(i) != loc) {
        return None;
    }
    let ip = map.decode(loc)?;
    let src = bytes.get(ip.checked_sub(map.lift_base)? as usize..)?;
    let op = Decoder::with_ip(64, src, ip, DecoderOptions::NONE).decode();
    op.has_rep_prefix().then(|| op.code())
}

// An alignment check on the critical path of a pointer chase costs more
// than the original barriers. Streaming loads have independent addresses.
fn dependent_loads(func: &Function, block: Block, loads: &[Inst]) -> bool {
    let mut dependent = EntitySet::<Value>::new();
    let mut next = loads.iter().copied().peekable();
    for inst in func.layout.block_insts(block) {
        let uses_load = func
            .dfg
            .inst_args(inst)
            .iter()
            .any(|&v| dependent.contains(func.dfg.resolve_aliases(v)));
        if next.next_if_eq(&inst).is_some() {
            if uses_load {
                return true;
            }
            if next.peek().is_none() {
                break;
            }
        } else if !uses_load {
            continue;
        }
        for &value in func.dfg.inst_results(inst) {
            dependent.insert(value);
        }
    }
    false
}

fn access_type(func: &Function, inst: Inst) -> Type {
    let dfg = &func.dfg;
    let value = if dfg.insts[inst].opcode() == Opcode::Store {
        dfg.inst_args(inst)[0]
    } else {
        dfg.first_result(inst)
    };
    dfg.value_type(value)
}

pub(super) fn order_guest_memory(func: &mut Function, bytes: &[u8], map: SourceLocMap) {
    let Some((guest, _)) = func
        .dfg
        .alias_regions
        .iter()
        .find(|(_, data)| data.user_id == GUEST_MEMORY_ID)
    else {
        return;
    };
    // Only fences added by this pass may move. Guest MFENCE etc. stay put.
    let original = func.dfg.num_insts();
    microlift::core::tso::insert_fences(func, Some(guest));
    let generated = original..func.dfg.num_insts();
    if generated.is_empty() {
        return;
    }
    let cfg = ControlFlowGraph::with_function(func);
    let blocks: Vec<_> = func
        .layout
        .blocks()
        .filter_map(|b| back_edge(func, &cfg, b).map(|back| (b, back)))
        .collect();
    for (block, back) in blocks {
        let mut ops = Vec::new();
        let mut barriers = Vec::new();
        let supported = func.layout.block_insts(block).all(|inst| {
            let data = &func.dfg.insts[inst];
            if generated.contains(&inst.index()) && data.opcode() == Opcode::Fence {
                barriers.push(inst);
            }
            if data.opcode().is_call() {
                return false;
            }
            if data.alias_region(&func.dfg) == Some(guest) {
                if !matches!(data.opcode(), Opcode::Load | Opcode::Store) {
                    return false;
                }
                ops.push(inst);
            }
            true
        });
        if !supported || ops.is_empty() || barriers.is_empty() {
            continue;
        }
        let opcode = |i: Inst| func.dfg.insts[i].opcode();
        if ops.iter().all(|&i| opcode(i) == Opcode::Load)
            && ((ops.len() == 1 && access_type(func, ops[0]) != types::I8)
                || dependent_loads(func, block, &ops))
        {
            continue;
        }
        // Keep store-to-load forwarding for pairs such as PUSH followed by POP.
        if ops.array_windows().any(|&[store, load]| {
            opcode(store) == Opcode::Store
                && opcode(load) == Opcode::Load
                && func.dfg.inst_args(store)[1] == func.dfg.inst_args(load)[0]
                && func.dfg.insts[store].load_store_offset()
                    == func.dfg.insts[load].load_store_offset()
        }) {
            continue;
        }
        // Fast-string stores can reorder within one instruction (Intel SDM vol. 3,
        // "Fast-String Operation and Out-of-Order Stores"). Loads still need acquire.
        let string = repeated_string(bytes, map, func, &ops);
        let copy = matches!(
            string,
            Some(
                Code::Movsb_m8_m8 | Code::Movsw_m16_m16 | Code::Movsd_m32_m32 | Code::Movsq_m64_m64
            )
        ) && ops.len() == 2
            && opcode(ops[0]) == Opcode::Load
            && opcode(ops[1]) == Opcode::Store;
        let fill = matches!(
            string,
            Some(
                Code::Stosb_m8_AL | Code::Stosw_m16_AX | Code::Stosd_m32_EAX | Code::Stosq_m64_RAX
            )
        ) && ops.len() == 1
            && opcode(ops[0]) == Opcode::Store;
        if copy || fill {
            ops.pop();
        }

        // Do not split a guest vector MOV into independently visible halves.
        // A REP chunk is different because it spans multiple guest elements.
        if ops.iter().any(|&i| {
            let ty = access_type(func, i);
            ty.bytes() > 8 && !(copy && ty.bytes() == 16 && ty.is_vector())
        }) {
            continue;
        }

        for inst in barriers {
            func.layout.remove_inst(inst);
        }
        // An acquire orders every later access, and a release every earlier
        // one. Only the transition to or from plain accesses needs a fence.
        let mut cursor = FuncCursor::new(func);
        for pred in cfg.pred_iter(block).filter(|p| p.block != back) {
            cursor.goto_inst(pred.inst);
            cursor.ins().fence();
        }
        for succ in cfg.succ_iter(block).filter(|&s| s != back) {
            cursor.goto_first_inst(succ);
            cursor.ins().fence();
        }
        // Splitting backwards avoids rescanning the suffix of a long block.
        for inst in ops.into_iter().rev() {
            cursor.goto_inst(inst);
            cursor.use_srcloc(inst);
            order_access(&mut cursor, inst);
        }
    }
}

fn order_access(c: &mut FuncCursor<'_>, inst: Inst) {
    let dfg = &c.func.dfg;
    let data = &dfg.insts[inst];
    let flags = data.memflags_data(dfg).unwrap();
    let offset = data.load_store_offset().unwrap();
    let (store, base) = match *dfg.inst_args(inst) {
        [addr] => (None, addr),
        [val, addr] => (Some(val), addr),
        _ => unreachable!(),
    };
    let value = store.unwrap_or_else(|| dfg.first_result(inst));
    let ty = dfg.value_type(value);
    let chunk = ty.bytes() == 16;
    let addr = if offset == 0 {
        base
    } else {
        c.ins().iadd_imm_s(base, i64::from(offset))
    };
    if ty == types::I8 {
        if let Some(v) = store {
            c.func.replace(inst).atomic_store(flags, v, addr);
        } else {
            c.func.replace(inst).atomic_load(ty, flags, addr);
        }
        return;
    }

    // LDAR/STLR require natural alignment. Keep the original unaligned access
    // on the cold arm so faults still name the same guest instruction.
    let fast = c.func.dfg.make_block();
    let slow = c.func.dfg.make_block();
    let join = c.func.dfg.make_block();
    let alignment = if chunk {
        types::I64.bytes()
    } else {
        ty.bytes()
    };
    let misaligned = c.ins().band_imm_u(addr, i64::from(alignment - 1));
    c.ins().brif(misaligned, slow, &[], fast, &[]);
    c.insert_block(fast);
    let bits = Type::int(ty.bits() as u16).unwrap();
    if let Some(v) = store {
        let v = cast(c, v, bits);
        c.ins().atomic_store(flags, v, addr);
        c.ins().jump(join, &[]);
    } else {
        let v = if chunk {
            let high = c.ins().iadd_imm_s(addr, i64::from(types::I64.bytes()));
            let lo = c.ins().atomic_load(types::I64, flags, addr);
            let hi = c.ins().atomic_load(types::I64, flags, high);
            let v = c.ins().scalar_to_vector(types::I64X2, lo);
            c.ins().insertlane(v, hi, 1)
        } else {
            c.ins().atomic_load(bits, flags, addr)
        };
        let v = cast(c, v, ty);
        c.ins().jump(join, &[v.into()]);
    }
    c.insert_block(slow);
    c.func.layout.set_cold(slow);
    if store.is_some() {
        c.ins().fence();
        c.next_inst();
        c.ins().jump(join, &[]);
    } else {
        let v = c.func.dfg.replace_result(value, ty);
        c.func.dfg.attach_block_param(join, value);
        c.next_inst();
        c.ins().fence();
        c.ins().jump(join, &[v.into()]);
    }
    c.insert_block(join);
}

fn cast(c: &mut FuncCursor<'_>, v: Value, ty: Type) -> Value {
    if c.func.dfg.value_type(v) == ty {
        v
    } else {
        c.ins().bitcast(
            ty,
            MemFlagsData::new().with_endianness(Endianness::Little),
            v,
        )
    }
}
