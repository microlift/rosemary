//! AArch64 tail links. The prefix runs before register allocation can reuse an incoming Q register.

use crate::core::pin::AARCH64_TAIL_GPRS;
use cranelift_codegen::ir::{Function, Opcode};

const BTI_JC: u32 = 0xd503_24df;
const CBZ_X: u32 = 0xb400_0000;
const CBNZ_X: u32 = 0xb500_0000;
const STP_Q: u32 = 0xad00_0000;
const LDP_Q: u32 = 0xad40_0000;
const MOVZ_X: u32 = 0xd280_0000;
const NOP: u32 = 0xd503_201f;
const PAIRS: u32 = 8;
const WORDS: u32 = (PAIRS + 3).next_multiple_of(super::TEXT_ALIGN as u32 / 4);

pub(super) fn emit(
    text: &mut Vec<u8>,
    func: &Function,
    offset: i32,
    bti: bool,
) -> crate::Result<()> {
    let params = &func.signature.params;
    let integers = params.iter().filter(|p| !p.value_type.is_vector()).count();
    let invalid =
        || crate::MicroliftError::CraneliftError("invalid AArch64 vector bank layout".into());
    let tag = *AARCH64_TAIL_GPRS
        .get(integers.saturating_sub(1))
        .ok_or_else(invalid)? as u32;
    let ctx = u32::from(AARCH64_TAIL_GPRS[0]);
    // LDP/STP have a signed seven-bit displacement in units of Q registers.
    if integers < 2 || offset < 0 || offset % 16 != 0 || offset / 16 + 14 > 63 {
        return Err(invalid());
    }
    let pinned = params.len() != integers;
    if pinned && forwards_vectors(func) {
        return Ok(());
    }

    let (skip, transfer) = if pinned {
        (CBNZ_X, LDP_Q)
    } else {
        (CBZ_X, STP_Q)
    };
    let mut words = [NOP; WORDS as usize];
    let branch = usize::from(bti);
    if bti {
        words[0] = BTI_JC;
    }
    words[branch] = skip | ((WORDS - branch as u32) << 5) | tag;
    for pair in 0..PAIRS {
        let first = pair * 2;
        let displacement = offset as u32 / 16 + first;
        words[branch + 1 + pair as usize] =
            transfer | (displacement << 15) | ((first + 1) << 10) | (ctx << 5) | first;
    }
    words[branch + 1 + PAIRS as usize] = MOVZ_X | (u32::from(pinned) << 5) | tag;
    for word in words {
        text.extend_from_slice(&word.to_le_bytes());
    }
    Ok(())
}

// A transparent body must never consume a stale vector, even on a cold exit.
fn forwards_vectors(func: &Function) -> bool {
    let dfg = &func.dfg;
    let entry = func.layout.entry_block().unwrap();
    let params = dfg.block_params(entry);
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            let args = dfg.inst_args(inst);
            match dfg.insts[inst].opcode() {
                Opcode::Return
                | Opcode::ReturnCall
                | Opcode::ReturnCallIndirect
                | Opcode::ReturnCallLink
                | Opcode::ReturnTo => {
                    // The indirect target and pad operands precede the register file.
                    let Some(start) = args.len().checked_sub(params.len()) else {
                        return false;
                    };
                    for (&arg, &param) in args[start..].iter().zip(params) {
                        if dfg.value_type(param).is_vector() && dfg.resolve_aliases(arg) != param {
                            return false;
                        }
                    }
                }
                _ if args.iter().any(|&a| dfg.value_type(a).is_vector()) => return false,
                _ => {}
            }
        }
    }
    true
}
