//! x86-64 decoding (iced-x86) and static control-flow classification for leader discovery.

use crate::arch::{ControlFlow, InstructionEffects};
use crate::core::AddressMode;
use iced_x86::{
    Decoder, DecoderOptions, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, OpKind,
    Register, RflagsBits,
};

/// Decodes every instruction in `bytes` from `ip`; invalid ones are kept so phase 2 emits a fault stub.
pub fn decode_region(bytes: &[u8], ip: u64) -> Vec<Instruction> {
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    let mut instructions = Vec::new();
    while decoder.can_decode() {
        let mut instruction = Instruction::default();
        decoder.decode_out(&mut instruction);
        instructions.push(instruction);
    }
    instructions
}

/// `None` only for an empty slice; a truncated or undecodable encoding is [`is_invalid`].
pub fn decode_one(bytes: &[u8], ip: u64) -> Option<Instruction> {
    if bytes.is_empty() {
        return None;
    }
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    let mut instruction = Instruction::default();
    decoder.decode_out(&mut instruction);
    Some(instruction)
}

/// Control-flow facts for leader discovery: listed `Jmp`/`Jcc`/`Loop` contribute `near_branch_target()`
/// (may be 0 for non-near forms), direct `CALL`s their callee, all else nothing.
pub fn control_flow(instruction: &Instruction) -> ControlFlow {
    if instruction.is_invalid() {
        return ControlFlow::invalid();
    }

    match instruction.mnemonic() {
        Mnemonic::Ud0 | Mnemonic::Ud1 | Mnemonic::Ud2 => ControlFlow::invalid(),
        Mnemonic::Jmp => {
            // Only near-branch jumps have a static target; indirect ones would report a bogus 0.
            if matches!(
                instruction.op0_kind(),
                OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
            ) {
                ControlFlow::direct_branch(instruction.near_branch_target())
            } else {
                ControlFlow::indirect_branch()
            }
        }
        Mnemonic::Je
        | Mnemonic::Jne
        | Mnemonic::Jb
        | Mnemonic::Jbe
        | Mnemonic::Ja
        | Mnemonic::Jae
        | Mnemonic::Jg
        | Mnemonic::Jge
        | Mnemonic::Jl
        | Mnemonic::Jle
        | Mnemonic::Js
        | Mnemonic::Jns
        | Mnemonic::Jo
        | Mnemonic::Jno
        | Mnemonic::Jp
        | Mnemonic::Jnp
        | Mnemonic::Jecxz
        | Mnemonic::Jrcxz
        | Mnemonic::Loop
        | Mnemonic::Loope
        | Mnemonic::Loopne => ControlFlow::cond_branch(instruction.near_branch_target()),
        Mnemonic::Xbegin => ControlFlow::cond_branch(instruction.near_branch_target()),
        Mnemonic::Xabort => ControlFlow::indirect_branch(),
        Mnemonic::Call => {
            // Only direct calls have a static target.
            if matches!(
                instruction.op0_kind(),
                OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
            ) {
                ControlFlow::call(Some(instruction.near_branch_target()))
            } else {
                ControlFlow::call(None)
            }
        }
        // A host-interpreted system entry may transfer control before the next instruction.
        _ if instruction.flow_control() == iced_x86::FlowControl::Call
            && instruction.mnemonic() != Mnemonic::Syscall => ControlFlow::call(None),
        Mnemonic::Ret | Mnemonic::Retf => ControlFlow::ret(),
        _ if instruction.flow_control() == iced_x86::FlowControl::Return => ControlFlow::ret(),
        _ => ControlFlow::fallthrough(),
    }
}

/// The lift-time address a `CALL` names: its target, or the slot of `CALL [RIP+disp]`.
pub fn called_slot(instruction: &Instruction, address_mode: AddressMode) -> Option<u64> {
    if instruction.mnemonic() != Mnemonic::Call {
        return None;
    }
    match instruction.op0_kind() {
        OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => {
            Some(instruction.near_branch_target())
        }
        OpKind::Memory => pointer_slot(instruction, address_mode),
        _ => None,
    }
}

/// The lift-time VA of an IP-relative memory operand that names one fixed slot.
pub fn pointer_slot(instruction: &Instruction, address_mode: AddressMode) -> Option<u64> {
    let ip_relative = match instruction.memory_base() {
        Register::RIP => true,
        // A wrapped 32-bit EIP address is only its lift-time VA at a fixed base.
        Register::EIP => address_mode == AddressMode::Direct,
        _ => false,
    };
    let fixed = ip_relative
        && instruction.memory_index() == Register::None
        && !matches!(instruction.memory_segment(), Register::FS | Register::GS);
    fixed.then(|| instruction.ip_rel_memory_address())
}

#[inline]
pub fn instr_ip(i: &Instruction) -> u64 {
    i.ip()
}

#[inline]
pub fn instr_next_ip(i: &Instruction) -> u64 {
    i.next_ip()
}

#[inline]
pub fn is_invalid(i: &Instruction) -> bool {
    i.is_invalid()
}

/// Register/memory effects from iced's instruction-info database.
pub fn instruction_effects(i: &Instruction) -> InstructionEffects {
    let mut factory = InstructionInfoFactory::new();
    let info = factory.info(i);

    let mut reads: Vec<String> = Vec::new();
    let mut writes: Vec<String> = Vec::new();

    for used in info.used_registers() {
        let reg = used.register();
        if reg == Register::None {
            continue;
        }
        let name = format!("{reg:?}").to_ascii_lowercase();
        match used.access() {
            OpAccess::Read | OpAccess::CondRead => push_unique(&mut reads, &name),
            OpAccess::Write | OpAccess::CondWrite => push_unique(&mut writes, &name),
            OpAccess::ReadWrite | OpAccess::ReadCondWrite => {
                push_unique(&mut reads, &name);
                push_unique(&mut writes, &name);
            }
            OpAccess::None | OpAccess::NoMemAccess => {}
        }
    }

    // iced has already folded the instruction pointer into its reported displacement.
    if i.is_ip_rel_memory_operand() && (i.mnemonic() == Mnemonic::Lea || !info.used_memory().is_empty()) {
        let pc = if i.memory_base() == Register::EIP { "eip" } else { "rip" };
        push_unique(&mut reads, pc);
    }

    // Status flags are folded in as pseudo-registers (`cf`, `zf`, ...).
    for (bit, name) in RFLAG_NAMES {
        if i.rflags_read() & bit != 0 {
            push_unique(&mut reads, name);
        }
        if i.rflags_modified() & bit != 0 {
            push_unique(&mut writes, name);
        }
    }

    let mut reads_memory = false;
    let mut writes_memory = false;
    for mem in info.used_memory() {
        match mem.segment() {
            Register::FS => push_unique(&mut reads, "fs_base"),
            Register::GS => push_unique(&mut reads, "gs_base"),
            _ => {}
        }
        match mem.access() {
            OpAccess::Read | OpAccess::CondRead => reads_memory = true,
            OpAccess::Write | OpAccess::CondWrite => writes_memory = true,
            OpAccess::ReadWrite | OpAccess::ReadCondWrite => {
                reads_memory = true;
                writes_memory = true;
            }
            OpAccess::None | OpAccess::NoMemAccess => {}
        }
    }

    match i.mnemonic() {
        Mnemonic::Rdfsbase => push_unique(&mut reads, "fs_base"),
        Mnemonic::Rdgsbase => push_unique(&mut reads, "gs_base"),
        Mnemonic::Wrfsbase => push_unique(&mut writes, "fs_base"),
        Mnemonic::Wrgsbase => push_unique(&mut writes, "gs_base"),
        _ => {}
    }

    InstructionEffects {
        reads,
        writes,
        reads_memory,
        writes_memory,
    }
}

fn push_unique(v: &mut Vec<String>, name: &str) {
    if !v.iter().any(|n| n == name) {
        v.push(name.to_string());
    }
}

/// Status-flag bit -> lower-case name, for [`InstructionEffects`].
const RFLAG_NAMES: [(u32, &str); 14] = [
    (RflagsBits::CF, "cf"),
    (RflagsBits::PF, "pf"),
    (RflagsBits::AF, "af"),
    (RflagsBits::ZF, "zf"),
    (RflagsBits::SF, "sf"),
    (RflagsBits::OF, "of"),
    (RflagsBits::DF, "df"),
    (RflagsBits::IF, "if"),
    (RflagsBits::AC, "ac"),
    (RflagsBits::UIF, "uif"),
    (RflagsBits::C0, "c0"),
    (RflagsBits::C1, "c1"),
    (RflagsBits::C2, "c2"),
    (RflagsBits::C3, "c3"),
];
