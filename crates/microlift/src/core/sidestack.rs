//! The side stack: predicts guest returns with the processor's own return predictor.
//!
//! A guest `CALL` that links pushes `<guest return address, pad>` and branches with link.
//! The **pad** is the host instruction after that branch. The matching `RET` pops the pair
//! and, if the addresses agree, returns to the pad, which enters the region for the return
//! address through a link cell.
//!
//! - **It only predicts.** A `RET` that pops any other address takes an ordinary link. Pairs
//!   are written whole, so a pad is only ever paired with the address it continues at.
//! - Every call pushes and every `RET` pops, even inside one region: a call that skipped its
//!   push would leave each outer `RET` one pair off. A call that does not link pushes an
//!   [`EMPTY`](SideStackEntry::EMPTY) pair, and so must a host that performs a call. A host
//!   that performs a `RET` must pop. A missed push or pop costs misses, never a wrong answer.
//! - `JMP` pushes nothing, so a tail-called function returns through its caller's pair. Nor
//!   does a `CALL` to the next instruction, which only reads the PC. A far `RET` pops like a
//!   near one, though the far `CALL` before it pushed nothing.
//! - The top pair's address is in Cranelift's pinned register, so the ISA needs
//!   `enable_pinned_reg`. It is in the context whenever host code runs.
//!   The entry thunk gives the host its register back.
//! - Nothing is on the host stack across a guest call. Regions are `tail_linked` functions,
//!   whose own return address is on the stack, as each linked call overwrites the link register.
//! - The stack wraps: deep recursion overwrites the oldest pairs, whose `RET`s then miss.
//! - Pads outlive their region, so retiring one clears its return cells. Unmapping it also
//!   needs [`SideStack::clear`](crate::runtime::SideStack::clear).
//!
//! Needs [`link_cells`](crate::core::LifterConfig::link_cells),
//! [`LinkDispatch::Pinned`](crate::core::link::LinkDispatch::Pinned) and
//! [`GuestArch::side_stack_offsets`]; inert otherwise. Takes the place of the call-return
//! ring and host call frames. Only compiles for aarch64.

use cranelift::prelude::*;
use cranelift_codegen::ir::{
    ExternalName, FuncRef, Function, GlobalValueData, UserExternalName, UserFuncName,
};
use cranelift_codegen::isa;
use std::collections::BTreeSet;

use super::{AddressMode, GuestArch, LiftEngine, LiftedCode, LifterConfig};
use crate::core::exit::{ExitReason, TransferKind};
use crate::core::link::{CODE_OFFSET, ENTRY_SIZE, IMAGE_BASE_OFFSET, LinkSiteKind};

/// One pair: a `RET` to `guest_pc` may return to the host address `pad`.
///
/// `#[repr(C)]`, exactly 16 bytes: lifted code stores both halves at once.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideStackEntry {
    pub guest_pc: u64,
    pub pad: u64,
}

impl SideStackEntry {
    /// Matches no return: its address is not canonical, so no guest code can be there.
    pub const EMPTY: Self = Self {
        guest_pc: 1 << 63,
        pad: 0,
    };
}

pub const PAIR_SIZE: u64 = 16;

/// Byte offset of [`SideStackEntry::pad`].
pub const PAD_OFFSET: i32 = 8;

/// Shape of the host's side stack; baked into every region, so changing it discards translations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SideStackConfig {
    /// Pair count; a power of two, as the wrap is a mask.
    pub entries: u32,
    /// Count each `RET` in the context, for diagnosis: it costs every return a store.
    pub count_returns: bool,
}

impl SideStackConfig {
    /// # Panics
    ///
    /// If `entries` is not a power of two.
    pub fn new(entries: u32) -> Self {
        assert!(
            entries.is_power_of_two(),
            "a side stack must have a power-of-two pair count, not {entries}"
        );
        Self {
            entries,
            count_returns: false,
        }
    }

    #[must_use]
    pub fn counting_returns(self, count_returns: bool) -> Self {
        Self {
            count_returns,
            ..self
        }
    }

    /// The stack's size and its alignment.
    pub fn bytes(&self) -> u64 {
        u64::from(self.entries) * PAIR_SIZE
    }

    /// The address `by` bytes from `top`, which wraps within the stack `top` is in.
    pub fn step(&self, top: u64, by: i64) -> u64 {
        let mask = self.bytes() - 1;
        (top & !mask) | (top.wrapping_add_signed(by) & mask)
    }
}

/// Context offset of the side stack ([`GuestArch::side_stack_offsets`]); `None` means never used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideStackOffsets {
    /// Offset of the top pair's address.
    pub top: i32,
    /// Offsets of the `u64` counts of `RET`s that matched their pair and that did not;
    /// kept only under [`SideStackConfig::count_returns`].
    pub matched: i32,
    pub missed: i32,
}

/// A guest call that pushes a pair if it links ([`LinkableExit::call`](super::LinkableExit::call)).
#[derive(Debug, Clone, Copy)]
pub struct LinkedCall {
    /// Where it returns to: a lift-time VA, and the same address at run time.
    pub resume: u64,
    pub return_pc: Value,
}

/// Namespace in which a region names the pad function for a link cell, by the cell's
/// index, until [`add_pads`] renumbers it.
pub(super) const PAD_NAMESPACE: u32 = 3;

/// Whether `config` lifts with a side stack, and its shape.
pub(super) fn active<A: GuestArch>(
    config: &LifterConfig,
) -> Option<(SideStackConfig, SideStackOffsets)> {
    super::pinned_abi_for::<A>(config)?;
    let offsets = A::side_stack_offsets().filter(|_| config.link_cells)?;
    Some((config.side_stack?, offsets))
}

/// Refuses to compile `code` for an ISA that would allocate the register it keeps the top in.
pub(crate) fn check_isa(code: &LiftedCode, isa: &dyn isa::TargetIsa) -> crate::Result<()> {
    let needed = code.func.signature.call_conv == isa::CallConv::TailLinked;
    if needed && !isa.flags().enable_pinned_reg() {
        return Err(crate::MicroliftError::CraneliftError(
            "a side stack needs an ISA with enable_pinned_reg".into(),
        ));
    }
    Ok(())
}

impl<A: GuestArch> LiftEngine<'_, A> {
    fn side_stack(&self) -> Option<(SideStackConfig, SideStackOffsets)> {
        if !self.pinned() {
            return None;
        }
        active::<A>(&self.config)
    }

    /// Whether calls push and returns pop.
    pub fn uses_side_stack(&self) -> bool {
        self.side_stack().is_some()
    }

    /// [`LinkableExit::call`](super::LinkableExit::call) for a call that returns to `resume`.
    pub fn linked_call(&self, resume: u64, return_pc: Value) -> Option<LinkedCall> {
        self.uses_side_stack()
            .then_some(LinkedCall { resume, return_pc })
    }

    /// Store the top in the context, for host code about to run.
    pub(crate) fn publish_side_stack(&mut self) {
        if let Some((_, offsets)) = self.side_stack() {
            let ctx_ptr = self.builder.use_var(A::context_ptr_var(&self.state));
            let top = self.builder.ins().get_pinned_reg(types::I64);
            self.ctx_store(top, ctx_ptr, offsets.top);
        }
    }

    /// Take the top back from the context, after host code that may have moved it.
    pub(super) fn reload_side_stack(&mut self) {
        if let Some((_, offsets)) = self.side_stack() {
            let ctx_ptr = self.builder.use_var(A::context_ptr_var(&self.state));
            let top = self.ctx_load(types::I64, ctx_ptr, offsets.top);
            self.builder.ins().set_pinned_reg(top);
        }
    }

    /// Move the top by `by` bytes, as [`SideStackConfig::step`] does; returns the old and new tops.
    fn step_side_stack(&mut self, config: SideStackConfig, by: i64) -> (Value, Value) {
        let mask = (config.bytes() - 1) as i64;
        let old = self.builder.ins().get_pinned_reg(types::I64);
        let moved = self.builder.ins().iadd_imm_s(old, by);
        let within = self.builder.ins().band_imm_u(moved, mask);
        let base = self.builder.ins().band_imm_s(old, !mask);
        let new = self.builder.ins().bor(base, within);
        self.builder.ins().set_pinned_reg(new);
        (old, new)
    }

    /// Push an [`EMPTY`](SideStackEntry::EMPTY) pair, for a call that does not link.
    pub(super) fn push_empty_pair(&mut self) {
        let Some((config, _)) = self.side_stack() else {
            return;
        };
        let (_, slot) = self.step_side_stack(config, -(PAIR_SIZE as i64));
        let empty = SideStackEntry::EMPTY.guest_pc as i64;
        let empty = self.builder.ins().iconst(types::I64, empty);
        let flags = self.side_stack_flags;
        self.builder.ins().store(flags, empty, slot, 0);
    }

    /// Terminate the block by calling `code`, pushing the pair that returns from `call`.
    pub(super) fn emit_linked_call(&mut self, code: Value, call: LinkedCall) {
        let (config, _) = self.side_stack().expect("only made with a side stack");
        let pad = self.return_pad(call.resume);
        let (_, slot) = self.step_side_stack(config, -(PAIR_SIZE as i64));
        let args = self.pinned_call_args();
        self.builder
            .ins()
            .return_call_link(pad, code, slot, call.return_pc, &args);
    }

    /// Pop a pair and return to its pad if it is about `target`, else fall through.
    ///
    /// Registers must already be synced. Terminates the block and leaves the builder in the
    /// miss. Emits nothing without a side stack.
    pub fn emit_side_stack_return(&mut self, target: Value) {
        let Some((config, offsets)) = self.side_stack() else {
            return;
        };
        let (pair, _) = self.step_side_stack(config, PAIR_SIZE as i64);
        let flags = self.side_stack_flags;
        let expected = self.builder.ins().load(types::I64, flags, pair, 0);
        let pad = self.builder.ins().load(types::I64, flags, pair, PAD_OFFSET);
        let matches = self.builder.ins().icmp(IntCC::Equal, expected, target);

        let hit = self.builder.create_block();
        let miss = self.builder.create_block();
        self.builder.ins().brif(matches, hit, &[], miss, &[]);
        self.builder.seal_block(hit);
        self.builder.seal_block(miss);

        self.builder.switch_to_block(hit);
        self.count_return(config, offsets.matched);
        // The continuation may dispatch on the PC, and a pad that cannot link reports it.
        let ctx_ptr = self.builder.use_var(A::context_ptr_var(&self.state));
        self.ctx_store(target, ctx_ptr, A::pc_offset());
        let sig = self.pinned_signature_ref();
        let args = self.pinned_call_args();
        self.builder.ins().return_to(sig, pad, &args);

        self.builder.switch_to_block(miss);
        self.count_return(config, offsets.missed);
    }

    fn count_return(&mut self, config: SideStackConfig, counter: i32) {
        if !config.count_returns {
            return;
        }
        let ctx_ptr = self.builder.use_var(A::context_ptr_var(&self.state));
        let count = self.ctx_load(types::I64, ctx_ptr, counter);
        let count = self.builder.ins().iadd_imm_s(count, 1);
        self.ctx_store(count, ctx_ptr, counter);
    }

    /// The function the pad of a call that returns to `resume` branches to.
    fn return_pad(&mut self, resume: u64) -> FuncRef {
        let cell = self.link_cell_for(resume, LinkSiteKind::CallReturn);
        if let Some(&pad) = self.return_pads.get(&cell) {
            return pad;
        }
        let signature = self.pinned_signature_ref();
        let name = UserExternalName {
            namespace: PAD_NAMESPACE,
            index: cell as u32,
        };
        let name = self.builder.func.declare_imported_user_function(name);
        let pad = self.builder.import_function(ExtFuncData {
            name: ExternalName::user(name),
            signature,
            // Near: a region's functions are placed together.
            colocated: true,
            patchable: false,
        });
        self.return_pads.insert(cell, pad);
        pad
    }
}

/// Appends the pad functions `code` names to its parts, and names them as such.
pub(super) fn add_pads<A: GuestArch>(code: &mut LiftedCode, config: &LifterConfig) {
    let mut cells = BTreeSet::new();
    for func in std::iter::once(&code.func).chain(&code.parts) {
        let names = func.params.user_named_funcs().values();
        let pads = names.filter(|name| name.namespace == PAD_NAMESPACE);
        cells.extend(pads.map(|name| name.index));
    }
    let cells: Vec<u32> = cells.into_iter().collect();
    // The body follows the imports and helpers, and its parts follow it.
    let first = code.imports.len() + code.helpers.len() + 1 + code.parts.len();
    for func in std::iter::once(&mut code.func).chain(&mut code.parts) {
        let names = func.params.user_named_funcs().iter();
        let pads: Vec<_> = names
            .filter(|(_, name)| name.namespace == PAD_NAMESPACE)
            .map(|(name_ref, name)| (name_ref, name.index))
            .collect();
        for (name_ref, cell) in pads {
            let position = cells.binary_search(&cell).expect("collected above");
            let name = UserExternalName {
                namespace: 0,
                index: (first + position) as u32,
            };
            func.params.reset_user_func_name(name_ref, name);
        }
    }
    let signature = &code.func.signature;
    let pads: Vec<Function> = cells
        .iter()
        .map(|&cell| build_pad::<A>(signature, cell, config.address_mode))
        .collect();
    code.parts.extend(pads);
}

/// Enters the region link cell `cell` names, else returns to the host, for which the
/// `RET` already stored the PC.
fn build_pad<A: GuestArch>(
    signature: &Signature,
    cell: u32,
    address_mode: AddressMode,
) -> Function {
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), signature.clone());
    let cells = func.declare_imported_user_function(UserExternalName {
        namespace: 1,
        index: 0,
    });
    let cells = func.create_global_value(GlobalValueData::Symbol {
        name: ExternalName::user(cells),
        offset: 0.into(),
        // Far, as in `link_cell_base`.
        colocated: false,
        tls: false,
    });

    let mut builder_ctx = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut func, &mut builder_ctx);
    let sig = builder.import_signature(signature.clone());
    let entry = builder.create_block();
    let hit = builder.create_block();
    let miss = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let args = builder.block_params(entry).to_vec();
    let ctx_ptr = args[0];

    let flags = MemFlagsData::trusted();
    let cells = builder.ins().symbol_value(types::I64, cells);
    let cell = builder
        .ins()
        .iadd_imm_s(cells, i64::from(cell) * ENTRY_SIZE as i64);
    let code = builder.ins().load(types::I64, flags, cell, CODE_OFFSET);
    builder.ins().brif(code, hit, &[], miss, &[]);

    builder.switch_to_block(hit);
    if address_mode == AddressMode::ImageBaseRelative {
        let image_base = builder
            .ins()
            .load(types::I64, flags, cell, IMAGE_BASE_OFFSET);
        builder
            .ins()
            .store(flags, image_base, ctx_ptr, A::image_base_offset());
    }
    builder.ins().return_call_indirect(sig, code, &args);

    builder.switch_to_block(miss);
    for (value, offset) in [
        (ExitReason::UnknownJump as i64, A::exit_reason_offset()),
        (TransferKind::Return as i64, A::exit_code_offset()),
    ] {
        let value = builder.ins().iconst(types::I32, value);
        builder.ins().store(flags, value, ctx_ptr, offset);
    }
    builder.ins().return_(&args);
    builder.seal_all_blocks();
    // Only stack-map layout consults this; a pad has none.
    builder.finalize(isa::TargetFrontendConfig {
        default_call_conv: crate::os::get_host_calling_conv(),
        pointer_width: target_lexicon::PointerWidth::U64,
        page_size_align_log2: 12,
    });
    func
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_is_the_size_lifted_code_steps_by() {
        assert_eq!(std::mem::size_of::<SideStackEntry>(), PAIR_SIZE as usize);
        assert_eq!(std::mem::offset_of!(SideStackEntry, guest_pc), 0);
        assert_eq!(
            std::mem::offset_of!(SideStackEntry, pad),
            PAD_OFFSET as usize
        );
    }

    #[test]
    fn steps_wrap_within_the_stack_both_ways() {
        let config = SideStackConfig::new(4);
        let base = 0x7000;
        assert_eq!(config.step(base, -16), base + 48);
        assert_eq!(config.step(base + 48, 16), base);
        assert_eq!(config.step(base + 16, 16), base + 32);
    }

    #[test]
    #[should_panic(expected = "power-of-two")]
    fn a_non_power_of_two_stack_is_refused() {
        SideStackConfig::new(100);
    }
}
