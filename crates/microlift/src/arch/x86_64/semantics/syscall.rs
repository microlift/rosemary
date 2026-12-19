use crate::lifter::Lifter;
use cranelift::prelude::types;
use iced_x86::{Instruction, Register};

impl<'a> Lifter<'a> {
    /// `SYSCALL`: inline host callback; the published PC is the return address (as `RCX` would be).
    pub(super) fn handle_syscall(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let rip_after = self.runtime_addr(instruction.next_ip());
        self.set_reg_val(Register::RCX, rip_after)?;
        let flags = self.packed_rflags(types::I64);
        self.set_reg_val(Register::R11, flags)?;
        self.emit_syscall_callback(Some(rip_after))
    }
}
