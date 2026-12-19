//! aarch64 context sync: inherent methods on `Lifter64` that the `GuestArch` impl delegates to.
//!
//! Integer state only; V registers are not synced yet.

use crate::arch::aarch64::Lifter64;
use crate::arch::aarch64::regs::{Aarch64RegState, FLAG_ORDER, GPR_ORDER};
use crate::core::exit::ExitReason;
use crate::core::regsync::RegSlot;
use cranelift::prelude::*;

pub const SP_SLOT: RegSlot = RegSlot::Extra(0);
pub const TPIDR_SLOT: RegSlot = RegSlot::Extra(1);

impl<'a> Lifter64<'a> {
    pub fn sync_registers(&mut self) -> crate::Result<()> {
        // Analysis IR never writes back.
        if self.config.analysis_mode {
            return Ok(());
        }
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);

        for &reg in &GPR_ORDER {
            let var = self.state.gprs[&reg];
            let val = self.builder.use_var(var);
            let offset = Aarch64RegState::get_gpr_offset(reg);
            self.ctx_store_reg(RegSlot::Gpr(reg as u8), val, ctx_ptr, offset);
        }

        let sp_val = self.builder.use_var(self.state.sp);
        let sp_off = Aarch64RegState::get_sp_offset();
        self.ctx_store_reg(SP_SLOT, sp_val, ctx_ptr, sp_off);

        for (i, &flag) in FLAG_ORDER.iter().enumerate() {
            let var = self.state.flags[&flag];
            let val = self.builder.use_var(var);
            let offset = Aarch64RegState::get_flag_offset(flag);
            self.ctx_store_reg(RegSlot::Flag(i as u8), val, ctx_ptr, offset);
        }

        let tpidr_val = self.builder.use_var(self.state.tpidr_el0);
        let tpidr_off = Aarch64RegState::get_tpidr_offset();
        self.ctx_store_reg(TPIDR_SLOT, tpidr_val, ctx_ptr, tpidr_off);

        Ok(())
    }

    /// [`sync_registers`](Self::sync_registers), then the PC and `exit_reason`.
    pub fn sync_to_context(&mut self, pc: Option<Value>, reason: ExitReason) -> crate::Result<()> {
        if self.config.analysis_mode {
            return Ok(());
        }
        self.sync_registers()?;
        self.flush_rip_and_reason(pc, reason)
    }

    pub fn load_state_from_context(&mut self) -> crate::Result<()> {
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);

        for &reg in &GPR_ORDER {
            let var = self.state.gprs[&reg];
            let offset = Aarch64RegState::get_gpr_offset(reg);
            let val = self.ctx_load_reg(types::I64, ctx_ptr, offset);
            self.builder.def_var(var, val);
        }

        let sp_val = self.ctx_load_reg(types::I64, ctx_ptr, Aarch64RegState::get_sp_offset());
        self.builder.def_var(self.state.sp, sp_val);

        for &flag in &FLAG_ORDER {
            let var = self.state.flags[&flag];
            let offset = Aarch64RegState::get_flag_offset(flag);
            let val = self.ctx_load_reg(types::I8, ctx_ptr, offset);
            self.builder.def_var(var, val);
        }

        let tpidr_val = self.ctx_load_reg(types::I64, ctx_ptr, Aarch64RegState::get_tpidr_offset());
        self.builder.def_var(self.state.tpidr_el0, tpidr_val);

        let image_base_val = self.image_base_at_entry(ctx_ptr);
        self.builder.def_var(self.state.image_base, image_base_val);

        Ok(())
    }
}
