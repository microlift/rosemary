//! x86-64 context sync: inherent methods on `Lifter<'a>` that the `GuestArch` impl delegates to.

use crate::arch::x86_64::Lifter;
use crate::arch::x86_64::lazy_flags;
use crate::arch::x86_64::regs::{FLAG_ORDER, GPR_ORDER, RegisterState};
use crate::core::bridge::RegMask;
use crate::core::exit::ExitReason;
use crate::core::fault::Field;
use crate::core::pin::PinnedReg;
use crate::core::regsync::RegSlot;
use cranelift::prelude::*;
use iced_x86::Register;

pub const FS_BASE_SLOT: RegSlot = RegSlot::Extra(0);
pub const GS_BASE_SLOT: RegSlot = RegSlot::Extra(1);

impl<'a> Lifter<'a> {
    /// Stores exactly the registers in `mask`; no PC, `exit_reason` or `exit_code`.
    pub fn sync_regs_masked(&mut self, mask: RegMask) -> crate::Result<()> {
        if self.config.analysis_mode || mask.is_empty() {
            return Ok(());
        }
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);

        for (i, &reg) in GPR_ORDER.iter().enumerate() {
            if !mask.has_gpr(i as u8) {
                continue;
            }
            let var = self.state.gprs[&reg];
            let val = self.builder.use_var(var);
            let offset = RegisterState::get_gpr_offset(reg)?;
            self.ctx_store(val, ctx_ptr, offset);
        }

        if mask.flags {
            for &flag in &FLAG_ORDER {
                let var = self.state.flags[&flag];
                let val = self.builder.use_var(var);
                let offset = RegisterState::get_flag_offset(flag)?;
                self.ctx_store(val, ctx_ptr, offset);
            }
        }

        for i in 0u8..16 {
            if !mask.has_vec(i) {
                continue;
            }
            if self.state.use_vector_xmm {
                let val = self.builder.use_var(self.state.xmms_vec[&i]);
                self.ctx_store(val, ctx_ptr, RegisterState::get_xmm_vec_offset(i));
            } else {
                let lo_val = self.builder.use_var(self.state.xmms_lo[&i]);
                let hi_val = self.builder.use_var(self.state.xmms_hi[&i]);
                self.ctx_store(lo_val, ctx_ptr, RegisterState::get_xmm_offset(i, false));
                self.ctx_store(hi_val, ctx_ptr, RegisterState::get_xmm_offset(i, true));
            }
        }

        if mask.segment_bases {
            let fs_base_val = self.builder.use_var(self.state.fs_base);
            self.ctx_store(fs_base_val, ctx_ptr, RegisterState::get_fs_base_offset());
            let gs_base_val = self.builder.use_var(self.state.gs_base);
            self.ctx_store(gs_base_val, ctx_ptr, RegisterState::get_gs_base_offset());
        }

        Ok(())
    }

    /// Reloads exactly the registers in `mask` (the read half of a
    /// [`BridgeEffects`](crate::core::bridge::BridgeEffects) mask); `image_base` is never reloaded.
    pub fn load_regs_masked(&mut self, mask: RegMask) -> crate::Result<()> {
        if self.config.analysis_mode || mask.is_empty() {
            return Ok(());
        }
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);

        for (i, &reg) in GPR_ORDER.iter().enumerate() {
            if !mask.has_gpr(i as u8) {
                continue;
            }
            let offset = RegisterState::get_gpr_offset(reg)?;
            let val = self.ctx_load(types::I64, ctx_ptr, offset);
            let var = self.state.gprs[&reg];
            self.builder.def_var(var, val);
            self.mark_written(RegSlot::Gpr(i as u8));
        }

        if mask.flags {
            self.state.flag_origin = None;
            for (i, &flag) in FLAG_ORDER.iter().enumerate() {
                let var = self.state.flags[&flag];
                let offset = RegisterState::get_flag_offset(flag)?;
                let val = self.ctx_load(types::I8, ctx_ptr, offset);
                self.builder.def_var(var, val);
                self.mark_written(RegSlot::Flag(i as u8));
            }
            self.reencode_lazy_flags();
        }

        for i in 0u8..16 {
            if !mask.has_vec(i) {
                continue;
            }
            if self.state.use_vector_xmm {
                let val =
                    self.ctx_load(types::I64X2, ctx_ptr, RegisterState::get_xmm_vec_offset(i));
                self.builder.def_var(self.state.xmms_vec[&i], val);
            } else {
                let lo_val =
                    self.ctx_load(types::I64, ctx_ptr, RegisterState::get_xmm_offset(i, false));
                let hi_val =
                    self.ctx_load(types::I64, ctx_ptr, RegisterState::get_xmm_offset(i, true));
                self.builder.def_var(self.state.xmms_lo[&i], lo_val);
                self.builder.def_var(self.state.xmms_hi[&i], hi_val);
            }
            self.mark_written(RegSlot::Vec(i));
            self.mark_written(RegSlot::VecHi(i));
        }

        if mask.segment_bases {
            let fs_base_val =
                self.ctx_load(types::I64, ctx_ptr, RegisterState::get_fs_base_offset());
            self.builder.def_var(self.state.fs_base, fs_base_val);
            let gs_base_val =
                self.ctx_load(types::I64, ctx_ptr, RegisterState::get_gs_base_offset());
            self.builder.def_var(self.state.gs_base, gs_base_val);
            self.mark_written(FS_BASE_SLOT);
            self.mark_written(GS_BASE_SLOT);
        }

        Ok(())
    }

    /// Whether `reg` travels in a machine register, so full sync and entry load skip it
    /// (masked syncs do not: the host reads the context then).
    fn pinned_gpr(&self, reg: Register) -> bool {
        match crate::arch::x86_64::regs::gpr_index(reg) {
            Some(i) => self.is_pinned(PinnedReg::gpr(i as u16)),
            None => false,
        }
    }

    /// Whether XMM `idx` is pinned; vector mode only.
    fn pinned_xmm(&self, idx: u8) -> bool {
        self.is_pinned(PinnedReg::vector(idx as u16))
    }

    /// Full sync of GPRs, flags, XMMs and segment bases, except pinned registers
    /// ([`crate::core::pin`]), which the entry thunk stores when the chain ends.
    pub fn sync_registers(&mut self) -> crate::Result<()> {
        // Analysis IR never writes back.
        if self.config.analysis_mode {
            return Ok(());
        }
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);

        // Each store is recorded so the prune ([`crate::core::regsync`]) can drop undefined registers.
        for (i, &reg) in GPR_ORDER.iter().enumerate() {
            if self.pinned_gpr(reg) {
                continue;
            }
            let var = self.state.gprs[&reg];
            let val = self.builder.use_var(var);
            let offset = RegisterState::get_gpr_offset(reg)?;
            self.ctx_store_reg(RegSlot::Gpr(i as u8), val, ctx_ptr, offset);
        }

        let lazy = self.lazy_flags().is_some();
        for (i, &flag) in FLAG_ORDER.iter().enumerate() {
            // Encoded in pinned slots; the thunk writes them back decoded.
            if lazy && lazy_flags::ENCODED.contains(&flag) {
                continue;
            }
            let var = self.state.flags[&flag];
            let val = self.builder.use_var(var);
            let offset = RegisterState::get_flag_offset(flag)?;
            self.ctx_store_reg(RegSlot::Flag(i as u8), val, ctx_ptr, offset);
        }

        if self.state.use_vector_xmm {
            for i in 0u8..16 {
                if self.pinned_xmm(i) {
                    continue;
                }
                let var = *self.state.xmms_vec.get(&i).unwrap();
                let val = self.builder.use_var(var);
                let offset = RegisterState::get_xmm_vec_offset(i);
                self.ctx_store_reg(RegSlot::Vec(i), val, ctx_ptr, offset);
            }
        } else {
            for i in 0u8..16 {
                let lo_var = *self.state.xmms_lo.get(&i).unwrap();
                let hi_var = *self.state.xmms_hi.get(&i).unwrap();
                let lo_val = self.builder.use_var(lo_var);
                let hi_val = self.builder.use_var(hi_var);
                let lo_off = RegisterState::get_xmm_offset(i, false);
                let hi_off = RegisterState::get_xmm_offset(i, true);
                self.ctx_store_reg(RegSlot::Vec(i), lo_val, ctx_ptr, lo_off);
                self.ctx_store_reg(RegSlot::VecHi(i), hi_val, ctx_ptr, hi_off);
            }
        }

        let fs_base_val = self.builder.use_var(self.state.fs_base);
        let fs_off = RegisterState::get_fs_base_offset();
        self.ctx_store_reg(FS_BASE_SLOT, fs_base_val, ctx_ptr, fs_off);
        let gs_base_val = self.builder.use_var(self.state.gs_base);
        let gs_off = RegisterState::get_gs_base_offset();
        self.ctx_store_reg(GS_BASE_SLOT, gs_base_val, ctx_ptr, gs_off);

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

    /// Store the flags the lazy encoding covers, as their variables hold them, for host code.
    pub(crate) fn store_encoded_flags(&mut self) -> crate::Result<()> {
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);
        for flag in lazy_flags::ENCODED {
            let val = self.builder.use_var(self.state.flags[&flag]);
            let offset = RegisterState::get_flag_offset(flag)?;
            self.ctx_store(val, ctx_ptr, offset);
        }
        Ok(())
    }

    /// Other half of [`Self::store_encoded_flags`]: host code may have changed them.
    pub(crate) fn load_encoded_flags(&mut self) -> crate::Result<()> {
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);
        self.state.flag_origin = None;
        for flag in lazy_flags::ENCODED {
            let offset = RegisterState::get_flag_offset(flag)?;
            let val = self.ctx_load(types::I8, ctx_ptr, offset);
            self.builder.def_var(self.state.flags[&flag], val);
            self.mark_written(RegSlot::Flag(flag as u8));
        }
        Ok(())
    }

    /// Every register the guest can see, with the value it holds now.
    pub(crate) fn fault_state(&mut self) -> Vec<(Field, Value)> {
        let mut state = Vec::with_capacity(GPR_ORDER.len() + FLAG_ORDER.len() + 32);
        let mut note = |builder: &mut FunctionBuilder, offset: i32, bytes: u8, var| {
            let field = Field {
                offset: offset as u32,
                bytes,
            };
            state.push((field, builder.use_var(var)));
        };
        for reg in GPR_ORDER {
            let offset = RegisterState::get_gpr_offset(reg).expect("GPR_ORDER holds only GPRs");
            note(&mut self.builder, offset, 8, self.state.gprs[&reg]);
        }
        for flag in FLAG_ORDER {
            let offset = RegisterState::get_flag_offset(flag).expect("FLAG_ORDER holds only flags");
            note(&mut self.builder, offset, 1, self.state.flags[&flag]);
        }
        for i in 0u8..16 {
            if self.state.use_vector_xmm {
                let offset = RegisterState::get_xmm_vec_offset(i);
                note(&mut self.builder, offset, 16, self.state.xmms_vec[&i]);
            } else {
                let (lo, hi) = (self.state.xmms_lo[&i], self.state.xmms_hi[&i]);
                note(
                    &mut self.builder,
                    RegisterState::get_xmm_offset(i, false),
                    8,
                    lo,
                );
                note(
                    &mut self.builder,
                    RegisterState::get_xmm_offset(i, true),
                    8,
                    hi,
                );
            }
        }
        state
    }

    /// Loads the region's entry state; pinned registers arrive as parameters and are skipped.
    pub fn load_state_from_context(&mut self) -> crate::Result<()> {
        let ctx_ptr = self.builder.use_var(self.state.context_ptr);

        // RIP is materialised from current_ip on sync.
        for &reg in &GPR_ORDER {
            if self.pinned_gpr(reg) {
                continue;
            }
            let var = self.state.gprs[&reg];
            let offset = RegisterState::get_gpr_offset(reg)?;
            let val = self.ctx_load_reg(types::I64, ctx_ptr, offset);
            self.builder.def_var(var, val);
        }

        self.state.flag_origin = None;
        let lazy = self.lazy_flags();
        for &flag in &FLAG_ORDER {
            if lazy.is_some() && lazy_flags::ENCODED.contains(&flag) {
                continue;
            }
            let var = self.state.flags[&flag];
            let offset = RegisterState::get_flag_offset(flag)?;
            let val = self.ctx_load_reg(types::I8, ctx_ptr, offset);
            self.builder.def_var(var, val);
        }
        if let Some(vars) = lazy {
            self.decode_lazy_flags(vars);
        }

        let image_base_val = self.image_base_at_entry(ctx_ptr);
        self.builder.def_var(self.state.image_base, image_base_val);

        if self.state.use_vector_xmm {
            for i in 0u8..16 {
                if self.pinned_xmm(i) {
                    continue;
                }
                let offset = RegisterState::get_xmm_vec_offset(i);
                let val = self.ctx_load_reg(types::I64X2, ctx_ptr, offset);
                let var = *self.state.xmms_vec.get(&i).unwrap();
                self.builder.def_var(var, val);
            }
        } else {
            for i in 0u8..16 {
                let lo_offset = RegisterState::get_xmm_offset(i, false);
                let hi_offset = RegisterState::get_xmm_offset(i, true);
                let lo_val = self.ctx_load_reg(types::I64, ctx_ptr, lo_offset);
                let hi_val = self.ctx_load_reg(types::I64, ctx_ptr, hi_offset);
                let lo_var = *self.state.xmms_lo.get(&i).unwrap();
                let hi_var = *self.state.xmms_hi.get(&i).unwrap();
                self.builder.def_var(lo_var, lo_val);
                self.builder.def_var(hi_var, hi_val);
            }
        }

        let fs_base_val =
            self.ctx_load_reg(types::I64, ctx_ptr, RegisterState::get_fs_base_offset());
        self.builder.def_var(self.state.fs_base, fs_base_val);

        let gs_base_val =
            self.ctx_load_reg(types::I64, ctx_ptr, RegisterState::get_gs_base_offset());
        self.builder.def_var(self.state.gs_base, gs_base_val);

        Ok(())
    }
}
