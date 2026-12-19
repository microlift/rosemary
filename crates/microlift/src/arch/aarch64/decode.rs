//! aarch64 decoding (yaxpeax-arm) and static control-flow classification.
//!
//! A64 is fixed 4-byte; yaxpeax instructions carry no address, so each is wrapped with its IP.

use crate::arch::ControlFlow;
use yaxpeax_arch::{Decoder, U8Reader};
use yaxpeax_arm::armv8::a64::{
    InstDecoder, Instruction as RawInst, Opcode, Operand, SIMDSizeCode, SizeCode,
};

/// A decoded A64 instruction tagged with its virtual address.
#[derive(Clone, Copy)]
pub struct A64Instr {
    pub ip: u64,
    pub inst: RawInst,
    /// Invalid words are kept so phase 2 can emit a fault stub.
    pub valid: bool,
}

// yaxpeax 0.4 accepts reserved shift encodings for these scalar instruction classes.
fn valid_encoding(word: u32, inst: &RawInst) -> bool {
    use Operand::{ImmShift, RegShift, Register, RegisterOrSP};
    // Register-offset transfers permit UXTW, LSL, SXTW and SXTX (option<1> = 1).
    if word & 0x3b20_4c00 == 0x3820_0800 {
        return false;
    }
    if word & 0x9fbe_0c00 == 0x0e20_0800
        && matches!(
            inst.opcode,
            Opcode::FABS
                | Opcode::FNEG
                | Opcode::FCMEQ
                | Opcode::FCMGT
                | Opcode::FCMGE
                | Opcode::FCMLT
                | Opcode::FCMLE
        )
    {
        return false;
    }
    // Scalar fixed-point conversions allow 1..=register_bits fractional bits.
    if word & 0x7f20_0000 == 0x1e00_0000 {
        let rmode = (word >> 19) & 3;
        if !matches!(rmode, 0 | 3) || (word >> 31 == 0 && word & (1 << 15) == 0) {
            return false;
        }
    }
    // Only half-precision FMOV uses o2 in the Advanced SIMD modified-immediate group.
    if word & 0x9ff8_0c00 == 0x0f00_0c00 && word & 0x2000_f000 != 0x0000_f000 {
        return false;
    }
    // Advanced SIMD structure transfers have bit 31 fixed to zero; multiple
    // structures also reserve bit 21 (single structures use it as R).
    if word & 0x3e00_0000 == 0x0c00_0000 && (word >> 31 != 0 || word & 0x0120_0000 == 0x0020_0000) {
        return false;
    }
    // Data-processing (register), op1 = 0: bit 21 is fixed at zero.
    if word & 0x1f20_0000 == 0x1a20_0000 {
        return false;
    }
    // Logical immediates encode a rotated run of ones shorter than its element.
    if word & 0x1f80_0000 == 0x1200_0000 {
        let n = (word >> 22) & 1;
        let imms = (word >> 10) & 63;
        let pattern = (n << 6) | (!imms & 63);
        if (word >> 31 == 0 && n != 0) || pattern < 2 {
            return false;
        }
        let levels = (1 << pattern.ilog2()) - 1;
        return imms & levels != levels;
    }
    match (inst.opcode, inst.operands) {
        (Opcode::Invalid | Opcode::UDF, _) => false,
        (Opcode::MSR, [Operand::PstateField(1 | 2), Operand::Imm16(immediate), ..]) => {
            immediate == 0
        }
        (Opcode::LDAPR | Opcode::LDAPRB | Opcode::LDAPRH, _) => (word >> 16) & 31 == 31,
        (
            Opcode::LDXR
            | Opcode::LDXRB
            | Opcode::LDXRH
            | Opcode::LDAXR
            | Opcode::LDAXRB
            | Opcode::LDAXRH,
            _,
        ) => word & 0x001f_7c00 == 0x001f_7c00,
        (
            Opcode::LDAR
            | Opcode::LDARB
            | Opcode::LDARH
            | Opcode::LDLAR
            | Opcode::LDLARB
            | Opcode::LDLARH
            | Opcode::STLR
            | Opcode::STLRB
            | Opcode::STLRH
            | Opcode::STLLR
            | Opcode::STLLRB
            | Opcode::STLLRH,
            _,
        ) => {
            word & 0x001f_7c00 == 0x001f_7c00 // Rs and Rt2
        }
        (Opcode::SB, _) => word & 0xf00 == 0,
        (Opcode::BFCVT, _) => word & 0xffff_fc00 == 0x1e63_4000,
        (
            Opcode::FADDP | Opcode::FMAXP | Opcode::FMINP | Opcode::FMAXNMP | Opcode::FMINNMP,
            [Operand::SIMDRegister(SIMDSizeCode::H, _), ..],
        ) => word & (1 << 22) == 0,
        (
            Opcode::SQRDMLSH,
            [
                Operand::SIMDRegister(..),
                _,
                Operand::SIMDRegisterElementsLane(..),
                _,
            ],
        ) if word & (1 << 29) == 0 => false,
        (
            Opcode::REV32,
            [
                Operand::SIMDRegisterElements(_, _, SIMDSizeCode::S | SIMDSizeCode::D),
                ..,
            ],
        )
        | (Opcode::REV64, [Operand::SIMDRegisterElements(_, _, SIMDSizeCode::D), ..])
        | (
            Opcode::REV16,
            [
                Operand::SIMDRegisterElements(
                    _,
                    _,
                    SIMDSizeCode::H | SIMDSizeCode::S | SIMDSizeCode::D,
                ),
                ..,
            ],
        ) => false,
        (
            Opcode::MUL
            | Opcode::MLA
            | Opcode::MLS
            | Opcode::SMAX
            | Opcode::SMIN
            | Opcode::UMAX
            | Opcode::UMIN
            | Opcode::SMAXP
            | Opcode::SMINP
            | Opcode::UMAXP
            | Opcode::UMINP
            | Opcode::SHADD
            | Opcode::UHADD
            | Opcode::SHSUB
            | Opcode::UHSUB
            | Opcode::SRHADD
            | Opcode::URHADD
            | Opcode::SABD
            | Opcode::UABD
            | Opcode::SABA
            | Opcode::UABA,
            [Operand::SIMDRegisterElements(_, _, SIMDSizeCode::D), ..],
        ) => false,
        (
            Opcode::ADD
            | Opcode::SUB
            | Opcode::SQADD
            | Opcode::UQADD
            | Opcode::SQSUB
            | Opcode::UQSUB
            | Opcode::SSHL
            | Opcode::USHL
            | Opcode::SQSHL
            | Opcode::UQSHL
            | Opcode::SRSHL
            | Opcode::URSHL
            | Opcode::SQRSHL
            | Opcode::UQRSHL
            | Opcode::CMEQ
            | Opcode::CMHI
            | Opcode::CMHS
            | Opcode::CMGE
            | Opcode::CMGT
            | Opcode::CMLE
            | Opcode::CMLT
            | Opcode::CMTST,
            [
                Operand::SIMDRegisterElements(SIMDSizeCode::D, _, SIMDSizeCode::D),
                ..,
            ],
        ) => false,
        (Opcode::FCMLA, [_, _, Operand::SIMDRegisterElementsLane(..), _]) => {
            if (word >> 22) & 3 == 2 {
                word & (1 << 21) == 0 // S elements use H alone for the pair index.
            } else {
                word & (1 << 30) != 0 || word & (1 << 11) == 0
            }
        }
        (Opcode::URECPE | Opcode::URSQRTE, _) => word & (1 << 22) == 0,
        (Opcode::FMAXV | Opcode::FMINV | Opcode::FMAXNMV | Opcode::FMINNMV, _) => {
            word & (1 << 22) == 0
        }
        (
            Opcode::SQDMLAL
            | Opcode::SQDMLAL2
            | Opcode::SQDMLSL
            | Opcode::SQDMLSL2
            | Opcode::SQDMULL
            | Opcode::SQDMULL2,
            _,
        ) => matches!((word >> 22) & 3, 1 | 2),
        (
            Opcode::FRINT32Z | Opcode::FRINT32X | Opcode::FRINT64Z | Opcode::FRINT64X,
            [Operand::SIMDRegister(SIMDSizeCode::H, _), ..],
        ) => false,
        (Opcode::FCVTXN | Opcode::FCVTXN2, _) => word & (1 << 22) != 0,
        (Opcode::PMUL, _) => (word >> 22) & 3 == 0,
        (
            Opcode::SHA512H
            | Opcode::SHA512H2
            | Opcode::SHA512SU1
            | Opcode::RAX1
            | Opcode::SM3PARTW1
            | Opcode::SM3PARTW2
            | Opcode::SM4EKEY,
            _,
        ) => word & 0xb000 == 0x8000,
        (Opcode::SHA512SU0 | Opcode::SM4E, _) => word & 0xffff_f800 == 0xcec0_8000,
        (Opcode::FCADD | Opcode::FCMLA, [_, _, Operand::SIMDRegisterElements(..), _]) => {
            (word >> 22) & 3 != 0
        }
        (Opcode::SQDMULH | Opcode::SQRDMULH | Opcode::SQRDMLAH | Opcode::SQRDMLSH, _) => {
            matches!((word >> 22) & 3, 1 | 2)
        }
        (Opcode::EOR3 | Opcode::BCAX | Opcode::SM3SS1, _) => word & (1 << 15) == 0,
        (
            Opcode::FADD
            | Opcode::FSUB
            | Opcode::FMUL
            | Opcode::FMULX
            | Opcode::FDIV
            | Opcode::FMLA
            | Opcode::FMLS
            | Opcode::FMAX
            | Opcode::FMIN
            | Opcode::FMAXNM
            | Opcode::FMINNM
            | Opcode::FADDP
            | Opcode::FMAXP
            | Opcode::FMINP
            | Opcode::FMAXNMP
            | Opcode::FMINNMP
            | Opcode::FABD
            | Opcode::FACGE
            | Opcode::FACGT
            | Opcode::FCMEQ
            | Opcode::FCMGE
            | Opcode::FCMGT
            | Opcode::FCMLE
            | Opcode::FCMLT
            | Opcode::FABS
            | Opcode::FNEG
            | Opcode::FRECPS
            | Opcode::FRSQRTS
            | Opcode::ADDP,
            [
                Operand::SIMDRegisterElements(SIMDSizeCode::D, _, SIMDSizeCode::D),
                ..,
            ],
        ) => false,
        (
            Opcode::ADD
            | Opcode::SUB
            | Opcode::ABS
            | Opcode::NEG
            | Opcode::CMEQ
            | Opcode::CMGE
            | Opcode::CMGT
            | Opcode::CMHI
            | Opcode::CMHS
            | Opcode::CMLE
            | Opcode::CMLT
            | Opcode::CMTST
            | Opcode::SSHL
            | Opcode::USHL
            | Opcode::SRSHL
            | Opcode::URSHL,
            [Operand::SIMDRegister(..), ..],
        ) => (word >> 22) & 3 == 3,
        (Opcode::SSHLL | Opcode::SSHLL2 | Opcode::USHLL | Opcode::USHLL2, _) => {
            word & (1 << 22) == 0 // immh<3> would require a 128-bit result element
        }
        (Opcode::SDOT | Opcode::UDOT, [_, _, Operand::SIMDRegisterElements(..), _]) => {
            (word >> 22) & 3 == 2
        }
        (
            Opcode::DUP,
            [
                Operand::SIMDRegisterElements(SIMDSizeCode::D, _, SIMDSizeCode::D),
                ..,
            ],
        ) => false,
        (Opcode::INS, _) => word & 0x40c0_0000 == 0x4000_0000,
        (Opcode::DUP | Opcode::SMOV | Opcode::UMOV, _) => word & 0x00c0_0000 == 0,
        (Opcode::FCMP | Opcode::FCMPE, _) => word & 7 == 0,
        (Opcode::AUTIASPPC | Opcode::AUTIBSPPC, _) => word & 31 == 31,
        // Interleaving two or more structures requires multiple lanes.
        (
            Opcode::LD2 | Opcode::LD3 | Opcode::LD4 | Opcode::ST2 | Opcode::ST3 | Opcode::ST4,
            [
                Operand::SIMDRegisterGroup(SIMDSizeCode::D, _, SIMDSizeCode::D, _),
                ..,
            ],
        ) => false,
        (
            Opcode::MOVZ | Opcode::MOVN | Opcode::MOVK,
            [Register(SizeCode::W, _), ImmShift(_, shift), ..],
        ) => shift < 32,
        (
            Opcode::ADD | Opcode::ADDS | Opcode::SUB | Opcode::SUBS,
            [_, RegisterOrSP(..), RegShift(_, amount, ..), _],
        ) => amount <= 4,
        (
            _,
            [
                Register(SizeCode::W, _),
                Register(SizeCode::W, _),
                RegShift(_, amount, SizeCode::W, _),
                _,
            ],
        ) => amount < 32,
        _ => true,
    }
}

// Correct operand and opcode fields the pinned decoder does not preserve.
fn correct_instruction(word: u32, inst: &mut RawInst) {
    use Operand::{SIMDRegisterElements, SIMDRegisterElementsLane};
    use SIMDSizeCode::{D, H, Q, S};
    // The indexed source can name the upper 64 bits even with a 64-bit destination.
    for operand in &mut inst.operands {
        if let SIMDRegisterElementsLane(width @ D, _, element, lane) = operand {
            let low_lanes = match element {
                SIMDSizeCode::B => 8,
                H => 4,
                S => 2,
                D => 1,
                Q => continue,
            };
            if *lane >= low_lanes {
                *width = Q;
            }
        }
    }
    match (inst.opcode, inst.operands) {
        (Opcode::MSR, [Operand::SystemReg(_), _, ..]) => {
            // yaxpeax 0.4 truncated Rt to four bits in the register form.
            inst.operands[1] = Operand::Register(SizeCode::X, (word & 31) as u16);
        }
        (Opcode::AUTIASPPC | Opcode::AUTIBSPPC | Opcode::RETAASPPC | Opcode::RETABSPPC, _) => {
            let imm16 = (word >> 5) & 0xffff;
            inst.operands[0] = Operand::PCOffset(-4 * i64::from(imm16));
        }
        (
            op @ (Opcode::FMLAL | Opcode::FMLSL),
            [
                _,
                SIMDRegisterElements(width, rn, H),
                SIMDRegisterElementsLane(_, rm, H, index),
                _,
            ],
        ) => {
            if (word >> 22) & 3 != 2 {
                inst.opcode = Opcode::Invalid;
                return;
            }
            // The half-precision source has the same lane count as the destination.
            inst.operands[1] = SIMDRegisterElements(if width == Q { D } else { S }, rn, H);
            inst.operands[2] = SIMDRegisterElementsLane(Q, rm, H, index);
            if word & (1 << 29) != 0 {
                inst.opcode = if op == Opcode::FMLAL {
                    Opcode::FMLAL2
                } else {
                    Opcode::FMLSL2
                };
            }
        }
        _ => {}
    }
}

// The decoder recognizes indexed FP16 long multiplies but misses their vector forms.
fn vector_fp16_long(word: u32) -> Option<RawInst> {
    use Operand::{Nothing, SIMDRegisterElements};
    use SIMDSizeCode::{D, H, Q, S};
    let high = match word & 0xbf60_fc00 {
        0x0e20_ec00 => false,
        0x2e20_cc00 => true,
        _ => return None,
    };
    let sub = word & (1 << 23) != 0;
    let opcode = match (high, sub) {
        (false, false) => Opcode::FMLAL,
        (false, true) => Opcode::FMLSL,
        (true, false) => Opcode::FMLAL2,
        (true, true) => Opcode::FMLSL2,
    };
    let (dest, source) = if word & (1 << 30) != 0 {
        (Q, D)
    } else {
        (D, S)
    };
    Some(RawInst {
        opcode,
        operands: [
            SIMDRegisterElements(dest, (word & 31) as u16, S),
            SIMDRegisterElements(source, ((word >> 5) & 31) as u16, H),
            SIMDRegisterElements(source, ((word >> 16) & 31) as u16, H),
            Nothing,
        ],
    })
}

fn decode_missing(word: u32) -> Option<RawInst> {
    if word & 0xffff_fc00 == 0x1e63_4000 {
        return Some(RawInst {
            opcode: Opcode::BFCVT,
            operands: [
                Operand::SIMDRegister(SIMDSizeCode::H, (word & 31) as u16),
                Operand::SIMDRegister(SIMDSizeCode::S, ((word >> 5) & 31) as u16),
                Operand::Nothing,
                Operand::Nothing,
            ],
        });
    }
    // FRINT32X/64X share registers and arrangement with their round-to-zero forms.
    if word & 0xbfbf_ec00 == 0x2e21_e800 {
        let z_form = (word & !(1 << 29)).to_le_bytes();
        let mut inst = InstDecoder::default()
            .decode(&mut U8Reader::new(&z_form[..]))
            .ok()?;
        inst.opcode = match inst.opcode {
            Opcode::FRINT32Z => Opcode::FRINT32X,
            Opcode::FRINT64Z => Opcode::FRINT64X,
            _ => return None,
        };
        return Some(inst);
    }
    vector_fp16_long(word)
}

pub fn decode_region(bytes: &[u8], ip: u64) -> Vec<A64Instr> {
    let decoder = InstDecoder::default();
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset + 4 <= bytes.len() {
        let word = &bytes[offset..offset + 4];
        let cur_ip = ip.wrapping_add(offset as u64);
        let mut reader = U8Reader::new(word);
        let bits = u32::from_le_bytes(word.try_into().unwrap());
        match decoder
            .decode(&mut reader)
            .ok()
            .or_else(|| decode_missing(bits))
        {
            Some(mut inst) => {
                correct_instruction(bits, &mut inst);
                out.push(A64Instr {
                    ip: cur_ip,
                    inst,
                    valid: valid_encoding(bits, &inst),
                });
            }
            None => out.push(A64Instr {
                ip: cur_ip,
                inst: RawInst {
                    opcode: Opcode::Invalid,
                    operands: [Operand::Nothing; 4],
                },
                valid: false,
            }),
        }
        offset += 4;
    }
    out
}

/// `None` if fewer than 4 bytes remain; an undecodable word yields `valid == false`.
pub fn decode_one(bytes: &[u8], ip: u64) -> Option<A64Instr> {
    if bytes.len() < 4 {
        return None;
    }
    decode_region(&bytes[..4], ip).into_iter().next()
}

fn branch_target(i: &A64Instr) -> Option<u64> {
    for op in &i.inst.operands {
        if let Operand::PCOffset(off) = op {
            return Some(i.ip.wrapping_add(*off as u64));
        }
    }
    None
}

pub(super) fn zero_register_branch(i: &A64Instr) -> Option<bool> {
    if !matches!(i.inst.operands[0], Operand::Register(_, 31)) {
        return None;
    }
    match i.inst.opcode {
        Opcode::CBZ | Opcode::TBZ => Some(true),
        Opcode::CBNZ | Opcode::TBNZ => Some(false),
        _ => None,
    }
}

pub fn control_flow(i: &A64Instr) -> ControlFlow {
    if !i.valid {
        return ControlFlow::invalid();
    }

    if let Some(taken) = zero_register_branch(i) {
        return if taken {
            branch_target(i)
                .map(ControlFlow::direct_branch)
                .unwrap_or_else(ControlFlow::indirect_branch)
        } else {
            ControlFlow::fallthrough()
        };
    }

    match i.inst.opcode {
        Opcode::B | Opcode::Bcc(14 | 15) | Opcode::BCcc(14 | 15) => branch_target(i)
            .map(ControlFlow::direct_branch)
            .unwrap_or_else(ControlFlow::indirect_branch),
        Opcode::Bcc(_)
        | Opcode::BCcc(_)
        | Opcode::CBZ
        | Opcode::CBNZ
        | Opcode::TBZ
        | Opcode::TBNZ => branch_target(i)
            .map(ControlFlow::cond_branch)
            .unwrap_or_else(ControlFlow::fallthrough),
        Opcode::BL => ControlFlow::call(branch_target(i)),
        Opcode::BLR | Opcode::BLRAA | Opcode::BLRAAZ | Opcode::BLRAB | Opcode::BLRABZ => {
            ControlFlow::call(None)
        }
        Opcode::BR | Opcode::BRAA | Opcode::BRAAZ | Opcode::BRAB | Opcode::BRABZ => {
            ControlFlow::indirect_branch()
        }
        Opcode::RET
        | Opcode::RETAA
        | Opcode::RETAB
        | Opcode::RETAASPPC
        | Opcode::RETABSPPC
        | Opcode::RETAASPPCR
        | Opcode::RETABSPPCR => ControlFlow::ret(),
        // Returning from an exception or debug state branches to the saved PC.
        Opcode::ERET | Opcode::ERETAA | Opcode::ERETAB | Opcode::DRPS => {
            ControlFlow::indirect_branch()
        }
        Opcode::BRK
        | Opcode::HLT
        | Opcode::DCPS1
        | Opcode::DCPS2
        | Opcode::DCPS3
        | Opcode::HVC
        | Opcode::SMC
        | Opcode::Invalid => ControlFlow::invalid(),
        _ => ControlFlow::fallthrough(),
    }
}

#[inline]
pub fn instr_ip(i: &A64Instr) -> u64 {
    i.ip
}

#[inline]
pub fn instr_next_ip(i: &A64Instr) -> u64 {
    i.ip.wrapping_add(4)
}

#[inline]
pub fn is_invalid(i: &A64Instr) -> bool {
    !i.valid
}
