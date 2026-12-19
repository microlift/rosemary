//! x86-64 guest frontend: registers, context, iced-x86 decode, sync and semantics,
//! wired together through the [`GuestArch`] impl for [`X86_64`].

pub mod abi;
pub mod context;
pub mod decode;
pub mod flag_effects;
pub mod jumptable;
pub mod lazy_flags;
pub mod pin;
pub mod regs;
pub mod semantics;
pub mod sync;
pub mod vex;

use crate::core::bridge::ImportKind;
use crate::core::exit::ExitReason;
use crate::core::{GuestArch, LiftEngine, LifterConfig};
use cranelift::prelude::*;
use cranelift_frontend::{FunctionBuilder, Variable};
use iced_x86::Instruction;
use semantics::Lowering;

use context::RegisterContext;
use regs::{
    FLAG_NAMES, FLAG_ORDER, GPR_NAMES, GPR_ORDER, RegisterState, SEGMENT_NAMES, SEGMENT_ORDER,
    XMM_HI_NAMES, XMM_NAMES,
};

pub struct X86_64;

/// The x86-64 monomorphization of the generic engine; semantics are inherent methods.
pub type Lifter<'a> = LiftEngine<'a, X86_64>;

impl GuestArch for X86_64 {
    /// No legal x86-64 encoding exceeds fifteen bytes.
    const MAX_INSTRUCTION_LEN: u64 = 15;

    type Instr = Instruction;
    type RegState = RegisterState;

    fn image_base_offset() -> i32 {
        std::mem::offset_of!(RegisterContext, control.image_base) as i32
    }

    fn pc_offset() -> i32 {
        std::mem::offset_of!(RegisterContext, rip) as i32
    }

    fn exit_reason_offset() -> i32 {
        std::mem::offset_of!(RegisterContext, control.exit_reason) as i32
    }

    fn exit_code_offset() -> i32 {
        std::mem::offset_of!(RegisterContext, control.exit_code) as i32
    }

    fn imported_function_va_offset() -> i32 {
        std::mem::offset_of!(RegisterContext, control.imported_function_va) as i32
    }

    fn callback_offsets() -> crate::core::callback::CallbackOffsets {
        crate::core::callback::CallbackOffsets {
            syscall: std::mem::offset_of!(RegisterContext, callbacks.handle_syscall) as i32,
            interpreter_fallback: std::mem::offset_of!(
                RegisterContext,
                callbacks.interpreter_fallback
            ) as i32,
        }
    }

    fn block_link_offsets() -> Option<crate::core::link::BlockLinkOffsets> {
        Some(crate::core::link::BlockLinkOffsets {
            table: std::mem::offset_of!(RegisterContext, link_table) as i32,
            hit: std::mem::offset_of!(RegisterContext, link_hit) as i32,
        })
    }

    fn host_frame_offsets() -> Option<crate::core::hostframe::HostFrameOffsets> {
        Some(crate::core::hostframe::HostFrameOffsets {
            depth: std::mem::offset_of!(RegisterContext, host_frame_depth) as i32,
        })
    }

    fn side_stack_offsets() -> Option<crate::core::sidestack::SideStackOffsets> {
        Some(crate::core::sidestack::SideStackOffsets {
            top: std::mem::offset_of!(RegisterContext, side_stack) as i32,
            matched: std::mem::offset_of!(RegisterContext, matched_returns) as i32,
            missed: std::mem::offset_of!(RegisterContext, missed_returns) as i32,
        })
    }

    fn call_return_offsets() -> Option<crate::core::callret::CallRetOffsets> {
        Some(crate::core::callret::CallRetOffsets {
            base: std::mem::offset_of!(RegisterContext, callret_base) as i32,
            offset: std::mem::offset_of!(RegisterContext, callret_off) as i32,
        })
    }

    /// `I64` for a GPR or a [`pin::LAZY_FLAGS`] slot, `I64X2` for an XMM; XMM is `None` without
    /// [`LifterConfig::use_vector_xmm`](crate::core::LifterConfig::use_vector_xmm) (scalar mode
    /// splits it in two). Out-of-range indices are `None`.
    fn pinned_slot_type(
        reg: crate::core::pin::PinnedReg,
        config: &LifterConfig,
    ) -> Option<cranelift::prelude::Type> {
        use crate::core::pin::RegClass;
        match reg.class {
            RegClass::Gpr => (reg.index < 16 || pin::LAZY_FLAGS.contains(&reg)).then_some(types::I64),
            RegClass::Vector => (config.use_vector_xmm && reg.index < 16).then_some(types::I64X2),
        }
    }

    fn pinned_slot_var(
        state: &Self::RegState,
        reg: crate::core::pin::PinnedReg,
    ) -> Option<Variable> {
        use crate::core::pin::RegClass;
        if let Some(slot) = pin::LAZY_FLAGS.iter().position(|&r| r == reg) {
            let vars = state.lazy_flags?;
            return Some([vars.kc, vars.a, vars.b][slot]);
        }
        match reg.class {
            RegClass::Gpr => regs::GPR_ORDER
                .get(reg.index as usize)
                .and_then(|r| state.gprs.get(r))
                .copied(),
            RegClass::Vector if reg.index < 16 => state.xmms_vec.get(&(reg.index as u8)).copied(),
            RegClass::Vector => None,
        }
    }

    /// The flag slots go together: any one alone would encode nothing.
    fn pinned_abi_supported(abi: &crate::core::pin::PinnedAbi) -> bool {
        let pinned = pin::LAZY_FLAGS.iter().filter(|&&r| abi.contains(r)).count();
        pinned == 0 || pinned == pin::LAZY_FLAGS.len()
    }

    fn load_unplaced_pinned(
        builder: &mut FunctionBuilder,
        ctx_ptr: Value,
        flags: MemFlagsData,
        reg: crate::core::pin::PinnedReg,
    ) -> Value {
        let slot = pin::LAZY_FLAGS
            .iter()
            .position(|&r| r == reg)
            .expect("the flag slots are this guest's only unplaced ones");
        lazy_flags::load_slot(builder, ctx_ptr, flags, slot)
    }

    fn store_unplaced_pinned(
        builder: &mut FunctionBuilder,
        ctx_ptr: Value,
        flags: MemFlagsData,
        slots: &[(crate::core::pin::PinnedReg, Value)],
    ) {
        if slots.is_empty() {
            return;
        }
        let value = |reg| {
            slots
                .iter()
                .find(|&&(r, _)| r == reg)
                .map(|&(_, v)| v)
                .expect("the flag slots are pinned together")
        };
        lazy_flags::store(builder, ctx_ptr, flags, pin::LAZY_FLAGS.map(value));
    }

    fn publish_unplaced_pinned(lifter: &mut Lifter<'_>) -> crate::Result<()> {
        if lifter.lazy_flags().is_some() {
            lifter.store_encoded_flags()?;
        }
        Ok(())
    }

    fn reload_unplaced_pinned(lifter: &mut Lifter<'_>) -> crate::Result<()> {
        if lifter.lazy_flags().is_some() {
            lifter.load_encoded_flags()?;
            lifter.reencode_lazy_flags();
        }
        Ok(())
    }

    fn settle_pinned(lifter: &mut Lifter<'_>) {
        lifter.settle_lazy_flags();
    }

    fn block_started(lifter: &mut Lifter<'_>) {
        lifter.state.unsettled = lazy_flags::Unsettled::None;
    }

    fn pinned_slot_offset(reg: crate::core::pin::PinnedReg) -> Option<i32> {
        use crate::core::pin::RegClass;
        match reg.class {
            RegClass::Gpr => regs::GPR_ORDER
                .get(reg.index as usize)
                .and_then(|&r| RegisterState::get_gpr_offset(r).ok()),
            RegClass::Vector => {
                (reg.index < 16).then(|| RegisterState::get_xmm_vec_offset(reg.index as u8))
            }
        }
    }

    fn context_ptr_var(state: &Self::RegState) -> Variable {
        state.context_ptr
    }

    fn image_base_var(state: &Self::RegState) -> Variable {
        state.image_base
    }

    fn new_state(builder: &mut FunctionBuilder, config: &LifterConfig) -> Self::RegState {
        RegisterState::from_config(builder, config)
    }

    /// One alias region per constant-offset field. `fpr` is absent: `ST(i)` is `TOP`-relative, so
    /// it needs one whole-array region; segment selectors have no SSA variable.
    fn context_fields(config: &LifterConfig) -> Vec<(i32, &'static str)> {
        let mut fields: Vec<(i32, &'static str)> = Vec::with_capacity(64);

        for (&reg, name) in GPR_ORDER.iter().zip(GPR_NAMES) {
            fields.push((
                RegisterState::get_gpr_offset(reg).expect("GPR_ORDER holds only GPRs"),
                name,
            ));
        }
        for (&flag, name) in FLAG_ORDER.iter().zip(FLAG_NAMES) {
            fields.push((
                RegisterState::get_flag_offset(flag).expect("FLAG_ORDER holds only flags"),
                name,
            ));
        }
        // Vector mode: one 16-byte field per XMM; scalar mode: two 8-byte halves.
        for i in 0u8..16 {
            if config.use_vector_xmm {
                fields.push((RegisterState::get_xmm_vec_offset(i), XMM_NAMES[i as usize]));
            } else {
                fields.push((
                    RegisterState::get_xmm_offset(i, false),
                    XMM_NAMES[i as usize],
                ));
                fields.push((
                    RegisterState::get_xmm_offset(i, true),
                    XMM_HI_NAMES[i as usize],
                ));
            }
        }
        fields.push((RegisterState::get_fs_base_offset(), "fs_base"));
        fields.push((RegisterState::get_gs_base_offset(), "gs_base"));
        // Selectors have no SSA variable but still need a region.
        for (&reg, &name) in SEGMENT_ORDER.iter().zip(SEGMENT_NAMES.iter()) {
            fields.push((
                RegisterState::get_segment_offset(reg).expect("SEGMENT_ORDER holds only selectors"),
                name,
            ));
        }

        // Control header, host hooks, x87/SSE control words.
        fields.push((Self::pc_offset(), "rip"));
        fields.push((Self::image_base_offset(), "image_base"));
        fields.push((Self::exit_reason_offset(), "exit_reason"));
        fields.push((Self::exit_code_offset(), "exit_code"));
        fields.push((Self::imported_function_va_offset(), "imported_function_va"));
        let callbacks = Self::callback_offsets();
        fields.push((callbacks.syscall, "callbacks.handle_syscall"));
        fields.push((
            callbacks.interpreter_fallback,
            "callbacks.interpreter_fallback",
        ));
        fields.push((std::mem::offset_of!(RegisterContext, mxcsr) as i32, "mxcsr"));
        fields.push((
            std::mem::offset_of!(RegisterContext, fpu_top) as i32,
            "fpu_top",
        ));
        fields.push((
            std::mem::offset_of!(RegisterContext, fpu_sw) as i32,
            "fpu_sw",
        ));
        fields.push((
            std::mem::offset_of!(RegisterContext, fpu_cw) as i32,
            "fpu_cw",
        ));
        fields.push((
            std::mem::offset_of!(RegisterContext, fpu_tag) as i32,
            "fpu_tag",
        ));
        if let Some(offsets) = Self::block_link_offsets() {
            fields.push((offsets.table, "link_table"));
            fields.push((offsets.hit, "link_hit"));
        }
        if let Some(offsets) = Self::call_return_offsets() {
            fields.push((offsets.base, "callret_base"));
            fields.push((offsets.offset, "callret_off"));
        }
        if let Some(offsets) = Self::host_frame_offsets() {
            fields.push((offsets.depth, "host_frame_depth"));
        }
        if let Some(offsets) = Self::side_stack_offsets() {
            fields.push((offsets.top, "side_stack"));
            fields.push((offsets.matched, "matched_returns"));
            fields.push((offsets.missed, "missed_returns"));
        }

        fields
    }

    fn decode_region(bytes: &[u8], ip: u64) -> Vec<Self::Instr> {
        decode::decode_region(bytes, ip)
    }

    fn decode_one(bytes: &[u8], ip: u64) -> Option<Self::Instr> {
        decode::decode_one(bytes, ip)
    }

    fn instr_ip(i: &Self::Instr) -> u64 {
        decode::instr_ip(i)
    }

    fn instr_next_ip(i: &Self::Instr) -> u64 {
        decode::instr_next_ip(i)
    }

    fn is_invalid(i: &Self::Instr) -> bool {
        decode::is_invalid(i)
    }

    fn control_flow(i: &Self::Instr) -> crate::arch::ControlFlow {
        decode::control_flow(i)
    }

    fn vector_operands(inst: &Instruction) -> u16 {
        let mut mask = 0;
        for i in 0..inst.op_count() {
            let reg = inst.op_register(i);
            if reg.is_xmm() && reg.number() < 16 {
                mask |= 1 << reg.number();
            }
        }
        mask
    }

    fn instruction_effects(i: &Self::Instr) -> Option<crate::arch::InstructionEffects> {
        Some(decode::instruction_effects(i))
    }

    fn flag_effects(i: &Self::Instr) -> Option<crate::core::flags::FlagEffects> {
        flag_effects::flag_effects(i)
    }

    fn resolved_indirect_targets(
        bytes: &[u8],
        base: u64,
        segments: &[crate::context::MemorySegment],
    ) -> crate::cfg::ResolvedTargets {
        crate::vsa::resolved_indirect_targets(bytes, base, segments)
    }

    fn jump_table_targets(
        bytes: &[u8],
        base: u64,
        segments: &[crate::context::MemorySegment],
    ) -> std::collections::HashMap<u64, crate::core::JumpTableInfo> {
        jumptable::analyze_jump_tables(bytes, base, segments)
            .into_iter()
            .map(|(ip, table)| {
                let extent = table.extent();
                (
                    ip,
                    crate::core::JumpTableInfo {
                        targets: table.targets,
                        extent,
                    },
                )
            })
            .collect()
    }

    fn interprets(lifter: &LiftEngine<'_, Self>, i: &Self::Instr) -> bool {
        matches!(lifter.lowering(i), Lowering::Interpret)
    }

    fn called_import(lifter: &LiftEngine<'_, Self>, i: &Self::Instr) -> Option<ImportKind> {
        decode::called_slot(i, lifter.config.address_mode).and_then(|va| lifter.lookup_import(va))
    }

    fn emit_return_exit(lifter: &mut LiftEngine<'_, Self>, target: Value) -> crate::Result<()> {
        lifter.emit_return_exit(target)
    }

    fn lift_instruction(lifter: &mut LiftEngine<'_, Self>, i: &Self::Instr) -> crate::Result<()> {
        lifter.handle_instruction(i)
    }

    fn may_fault(i: &Self::Instr) -> bool {
        use iced_x86::{Mnemonic, OpKind};
        let addresses = |kind| {
            matches!(
                kind,
                OpKind::Memory
                    | OpKind::MemorySegSI
                    | OpKind::MemorySegESI
                    | OpKind::MemorySegRSI
                    | OpKind::MemorySegDI
                    | OpKind::MemorySegEDI
                    | OpKind::MemorySegRDI
                    | OpKind::MemoryESDI
                    | OpKind::MemoryESEDI
                    | OpKind::MemoryESRDI
            )
        };
        let touches = (0..i.op_count()).any(|n| addresses(i.op_kind(n)));
        let only_addresses = matches!(
            i.mnemonic(),
            Mnemonic::Lea
                | Mnemonic::Nop
                | Mnemonic::Prefetch
                | Mnemonic::Prefetchnta
                | Mnemonic::Prefetcht0
                | Mnemonic::Prefetcht1
                | Mnemonic::Prefetcht2
                | Mnemonic::Prefetchw
        );
        (touches && !only_addresses) || i.stack_pointer_increment() != 0
    }

    fn fault_state(lifter: &mut LiftEngine<'_, Self>) -> Vec<(crate::core::fault::Field, Value)> {
        lifter.fault_state()
    }

    fn load_state_from_context(lifter: &mut LiftEngine<'_, Self>) -> crate::Result<()> {
        lifter.load_state_from_context()
    }

    fn sync_registers(lifter: &mut LiftEngine<'_, Self>) -> crate::Result<()> {
        lifter.sync_registers()
    }

    fn sync_to_context(
        lifter: &mut LiftEngine<'_, Self>,
        pc: Option<Value>,
        reason: ExitReason,
    ) -> crate::Result<()> {
        lifter.sync_to_context(pc, reason)
    }
}
