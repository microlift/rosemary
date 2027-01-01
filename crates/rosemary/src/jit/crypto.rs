//! Use Arm crypto instructions for Microlift's outlined kernels.

use microlift::core::LiftedCode;
use microlift::core::crypto::aes::AesKernel;
use microlift::core::crypto::clmul;
use microlift::core::crypto::crc32::{Crc32Kernel, Polynomial};
use microlift::core::symbol::{HostImport, HostSymbol, RUNTIME_PROVIDER};
use microlift::cranelift_codegen::ir::{ExternalName, Signature, UserExternalName};
use static_init::dynamic;
use std::arch::aarch64::*;

#[repr(C)]
struct Pair(u64, u64);

#[target_feature(enable = "aes")]
unsafe extern "C" fn round<const DECRYPT: bool, const LAST: bool>(
    lo: u64,
    hi: u64,
    key_lo: u64,
    key_hi: u64,
    _tables: u64,
) -> Pair {
    // Arm adds the key before substitution. AES-NI adds it after the round.
    let state = vreinterpretq_u8_u64(vcombine_u64(vcreate_u64(lo), vcreate_u64(hi)));
    let zero = vdupq_n_u8(0);
    let out = if DECRYPT {
        let v = vaesdq_u8(state, zero);
        if LAST { v } else { vaesimcq_u8(v) }
    } else {
        let v = vaeseq_u8(state, zero);
        if LAST { v } else { vaesmcq_u8(v) }
    };
    let words = vreinterpretq_u64_u8(out);
    Pair(
        vgetq_lane_u64::<0>(words) ^ key_lo,
        vgetq_lane_u64::<1>(words) ^ key_hi,
    )
}

#[target_feature(enable = "aes")]
unsafe extern "C" fn mix<const INVERSE: bool>(lo: u64, hi: u64, _tables: u64) -> Pair {
    let state = vreinterpretq_u8_u64(vcombine_u64(vcreate_u64(lo), vcreate_u64(hi)));
    let words = vreinterpretq_u64_u8(if INVERSE {
        vaesimcq_u8(state)
    } else {
        vaesmcq_u8(state)
    });
    Pair(vgetq_lane_u64::<0>(words), vgetq_lane_u64::<1>(words))
}

#[target_feature(enable = "aes")]
unsafe extern "C" fn multiply(a: u64, b: u64) -> Pair {
    let product = vmull_p64(a, b);
    Pair(product as u64, (product >> 64) as u64)
}

#[target_feature(enable = "crc")]
unsafe extern "C" fn crc32c<const BITS: u32>(crc: u32, value: u64, _table: u64) -> u32 {
    match BITS {
        8 => __crc32cb(crc, value as u8),
        16 => __crc32ch(crc, value as u16),
        32 => __crc32cw(crc, value as u32),
        64 => __crc32cd(crc, value),
        _ => unreachable!(),
    }
}

#[target_feature(enable = "crc")]
unsafe extern "C" fn crc32<const BITS: u32>(crc: u32, value: u64, _table: u64) -> u32 {
    match BITS {
        8 => __crc32b(crc, value as u8),
        16 => __crc32h(crc, value as u16),
        32 => __crc32w(crc, value as u32),
        64 => __crc32d(crc, value),
        _ => unreachable!(),
    }
}

pub(crate) fn imports() -> &'static [HostImport] {
    #[dynamic(lazy)]
    static IMPORTS: Vec<HostImport> = {
        let mut native = Vec::new();
        let mut add = |name: &str, signature: Signature, address: usize| {
            native.push(HostImport {
                symbol: HostSymbol::function(RUNTIME_PROVIDER, name, &signature),
                signature,
                address,
            })
        };
        let abi = microlift::os::get_host_calling_conv();
        if std::arch::is_aarch64_feature_detected!("aes") {
            for (op, f) in [
                (AesKernel::Enc, round::<false, false> as *const ()),
                (AesKernel::EncLast, round::<false, true> as *const ()),
                (AesKernel::Dec, round::<true, false> as *const ()),
                (AesKernel::DecLast, round::<true, true> as *const ()),
                (AesKernel::MixColumns, mix::<false> as *const ()),
                (AesKernel::InvMixColumns, mix::<true> as *const ()),
            ] {
                add(op.symbol(), op.signature(abi), f as usize);
            }
            add(
                clmul::CLMUL_SYMBOL,
                clmul::clmul_signature(abi),
                multiply as *const () as usize,
            );
        }
        if std::arch::is_aarch64_feature_detected!("crc") {
            use Polynomial::{Castagnoli, Ieee};
            for (polynomial, bits, f) in [
                (Castagnoli, 8, crc32c::<8> as *const ()),
                (Castagnoli, 16, crc32c::<16> as *const ()),
                (Castagnoli, 32, crc32c::<32> as *const ()),
                (Castagnoli, 64, crc32c::<64> as *const ()),
                (Ieee, 8, crc32::<8> as *const ()),
                (Ieee, 16, crc32::<16> as *const ()),
                (Ieee, 32, crc32::<32> as *const ()),
                (Ieee, 64, crc32::<64> as *const ()),
            ] {
                let op = Crc32Kernel { polynomial, bits };
                add(op.symbol(), op.signature(abi), f as usize);
            }
        }
        native
    };
    &IMPORTS
}

#[derive(Clone, Copy)]
enum Slot {
    Import(usize),
    Helper(usize),
}

pub(super) fn specialize(code: &mut LiftedCode) {
    if code.helpers.is_empty() {
        return;
    }
    // Namespace zero numbers imports first, then helpers, then the body and parts.
    let base = code.imports.len();
    let mut slots = Vec::with_capacity(code.helpers.len());
    let mut kept = 0;
    code.helpers.retain(|helper| {
        if let Some(import) = imports().iter().find(|i| {
            i.symbol.name.as_ref() == helper.name
                && i.signature.params == helper.func.signature.params
                && i.signature.returns == helper.func.signature.returns
        }) {
            slots.push(Slot::Import(code.imports.len()));
            code.imports.push(import.clone());
            false
        } else {
            slots.push(Slot::Helper(kept));
            kept += 1;
            true
        }
    });
    if code.imports.len() == base {
        return;
    }
    // Kept helpers too: their own references are numbered the same way.
    let helpers = code.helpers.iter_mut().map(|helper| &mut helper.func);
    for func in std::iter::once(&mut code.func)
        .chain(&mut code.parts)
        .chain(helpers)
    {
        let mut names = Vec::new();
        for (id, data) in &func.dfg.ext_funcs {
            let ExternalName::User(key) = data.name else {
                continue;
            };
            let name = &func.params.user_named_funcs()[key];
            if name.namespace != 0 {
                continue;
            }
            let Some(slot) = (name.index as usize)
                .checked_sub(base)
                .and_then(|i| slots.get(i))
            else {
                continue;
            };
            names.push((id, key, *slot));
        }
        for (id, key, slot) in names {
            let index = match slot {
                Slot::Import(i) => {
                    let signature = func.import_signature(code.imports[i].signature.clone());
                    func.dfg.ext_funcs[id].signature = signature;
                    i
                }
                Slot::Helper(i) => code.imports.len() + i,
            };
            func.params.reset_user_func_name(
                key,
                UserExternalName {
                    namespace: 0,
                    index: index as u32,
                },
            );
        }
    }
}
