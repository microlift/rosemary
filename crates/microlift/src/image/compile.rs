//! Compiling a lift to position-independent code.

mod vectors;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::function::{FunctionParameters, FunctionStencil};
use cranelift_codegen::ir::{ExternalName, Function, UserExternalName};
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::{MachReloc, RelocTarget};

use super::{CodeObject, GotRef, GotRefKind, GotTarget, RegionMeta, RegionObject, TEXT_ALIGN};
use crate::core::fault::{FaultPoints, FaultStates};
use crate::core::srcloc::{GuestCodeMap, GuestCodeRange, SourceLocMap};
use crate::core::symbol::{DataTarget, HostSymbol};
use crate::core::{HelperFunction, LiftedCode};

/// Compiles lifts for one ISA, which must be position-independent (`is_pic`).
///
/// Shared between threads: helpers are compiled once, by whichever thread needs one
/// first, and handed to every region that calls them.
pub struct PicCompiler {
    isa: Arc<dyn TargetIsa>,
    helpers: Mutex<HashMap<&'static str, Arc<CodeObject>>>,
    thunks: [Mutex<Option<Arc<CompiledThunk>>>; 2],
}

struct CompiledThunk {
    stencil: FunctionStencil,
    text: Vec<u8>,
    relocs: Vec<MachReloc>,
}

impl PicCompiler {
    pub fn new(isa: Arc<dyn TargetIsa>) -> crate::Result<Self> {
        if !isa.flags().is_pic() {
            return Err(crate::MicroliftError::CraneliftError(
                "position-independent compilation needs an ISA with is_pic".into(),
            ));
        }
        Ok(Self {
            isa,
            helpers: Mutex::default(),
            thunks: Default::default(),
        })
    }

    pub fn isa(&self) -> &dyn TargetIsa {
        &*self.isa
    }

    /// Compiles `code`: the body at offset 0, then its parts, then the entry thunk.
    pub fn compile(&self, code: LiftedCode) -> crate::Result<RegionObject> {
        crate::backend::check_pic(&code, self.isa())?;
        if code.lazy_vectors.is_some()
            && !matches!(
                self.isa.triple().architecture,
                target_lexicon::Architecture::Aarch64(target_lexicon::Aarch64Architecture::Aarch64)
            )
        {
            return Err(crate::MicroliftError::CraneliftError(
                "lazy vector links require AArch64".into(),
            ));
        }
        let helpers: Vec<(&'static str, Arc<CodeObject>)> = code
            .helpers
            .into_iter()
            .map(|helper| Ok((helper.name, self.helper(helper)?)))
            .collect::<crate::Result<_>>()?;

        let functions = code.imports.len() + helpers.len();
        let cells = !code.link_sites.is_empty() as usize;
        let names = |name: UserExternalName| -> crate::Result<GotTarget> {
            let index = name.index as usize;
            let target = match name.namespace {
                0 if index < code.imports.len() => {
                    Some(GotTarget::Host(code.imports[index].symbol.clone()))
                }
                0 if index < functions => {
                    Some(GotTarget::Helper(helpers[index - code.imports.len()].0))
                }
                0 if index == functions => Some(GotTarget::Body),
                1 if index < cells => Some(GotTarget::Cells),
                1 if index < cells + code.data_objects.len() => {
                    Some(GotTarget::Table(code.data_objects[index - cells].name))
                }
                1 => code
                    .data_imports
                    .get(index - cells - code.data_objects.len())
                    .map(|import| match &import.target {
                        DataTarget::Host(symbol) => GotTarget::Host(symbol.clone()),
                        DataTarget::GuestAddress(va) => GotTarget::GuestAddress(*va),
                    }),
                _ => None,
            };
            target.ok_or_else(|| {
                crate::MicroliftError::CraneliftError(format!(
                    "relocation to {name:?} names nothing the lift declared"
                ))
            })
        };

        let mut object = CodeObject::default();
        let mut branches = Vec::new();
        let mut ranges = Vec::new();
        let mut faults = FaultStates::default();
        let mut starts = Vec::new();
        let functions_and_points = std::iter::once(code.func)
            .chain(code.parts)
            .enumerate()
            .map(|(index, func)| (func, code.fault_points.get(index)));
        for (func, points) in functions_and_points {
            let start = aligned_end(&object);
            if let Some(offset) = code.lazy_vectors {
                object.text.resize(start as usize, 0);
                vectors::emit(
                    &mut object.text,
                    &func,
                    offset,
                    self.isa.is_branch_protection_enabled(),
                )?;
            }
            let body = aligned_end(&object);
            let map = self.compile_into(
                &mut object,
                &mut branches,
                func,
                Some(code.source_map),
                points,
                &names,
            )?;
            faults.append(map.faults(), body);
            ranges.extend(map.ranges().iter().map(|range| GuestCodeRange {
                start: body + range.start,
                end: body + range.end,
                ..*range
            }));
            starts.push(start);
        }
        for branch in &branches {
            let part = (branch.callee as usize).checked_sub(functions);
            let target = part.and_then(|part| starts.get(part)).ok_or_else(|| {
                crate::MicroliftError::CraneliftError(
                    "a near branch to something other than a part".into(),
                )
            })?;
            branch.patch(&mut object.text, *target)?;
        }
        let direct_entries = code
            .resume_parts
            .iter()
            .map(|&part| starts[1 + part as usize])
            .collect();
        let entry = match code.entry_thunk {
            Some(thunk) => {
                let at = aligned_end(&object);
                let compiled = self.thunk(&thunk, code.sole_entry)?;
                object.text.resize(at as usize, 0);
                object.text.extend_from_slice(&compiled.text);
                Self::relocate(
                    &mut object,
                    at,
                    &mut Vec::new(),
                    &thunk.params,
                    &compiled.relocs,
                    &names,
                )?;
                at
            }
            None => 0,
        };
        Ok(RegionObject {
            code: object,
            entry,
            link_target: 0,
            helpers,
            tables: code.data_objects,
            meta: RegionMeta {
                lift_base: code.lift_base,
                resume_points: code.resume_points,
                covered: code.covered,
                data_dependencies: code.data_dependencies,
                link_sites: code.link_sites,
                import_decisions: code.import_decisions,
                direct_entries,
                map: GuestCodeMap::from_ranges(ranges).with_faults(faults),
            },
        })
    }

    fn helper(&self, helper: HelperFunction) -> crate::Result<Arc<CodeObject>> {
        if let Some(done) = self.lock().get(helper.name) {
            return Ok(Arc::clone(done));
        }
        // Helper bodies call nothing the lift declared.
        let names = |name: UserExternalName| -> crate::Result<GotTarget> {
            Err(crate::MicroliftError::CraneliftError(format!(
                "helper `{}` names {name:?}",
                helper.name
            )))
        };
        let mut object = CodeObject::default();
        self.compile_into(
            &mut object,
            &mut Vec::new(),
            helper.func,
            None,
            None,
            &names,
        )?;
        let object = Arc::new(object);
        // Two threads may both compile a helper; the first one stored is shared.
        Ok(Arc::clone(self.lock().entry(helper.name).or_insert(object)))
    }

    fn thunk(&self, func: &Function, sole_entry: bool) -> crate::Result<Arc<CompiledThunk>> {
        // Keep one template per entry shape. The body and guest PC are relocated per region.
        let slot = &self.thunks[usize::from(sole_entry)];
        let lock = || slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = lock().as_ref().filter(|t| t.stencil == func.stencil) {
            return Ok(Arc::clone(hit));
        }
        let mut ctx = cranelift_codegen::Context::for_function(func.clone());
        let compiled = ctx
            .compile(&*self.isa, &mut ControlPlane::default())
            .map_err(|e| crate::MicroliftError::CraneliftError(format!("{:?}", e.inner)))?;
        let thunk = Arc::new(CompiledThunk {
            stencil: func.stencil.clone(),
            text: compiled.code_buffer().to_vec(),
            relocs: compiled.buffer.relocs().to_vec(),
        });
        *lock() = Some(Arc::clone(&thunk));
        Ok(thunk)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<&'static str, Arc<CodeObject>>> {
        self.helpers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Compiles `func` onto the end of `object`; returns its guest map, relative to
    /// the function's start, given a source map. Branches to the region's other functions
    /// are added to `branches`, to patch once those are placed.
    fn compile_into(
        &self,
        object: &mut CodeObject,
        branches: &mut Vec<Branch>,
        func: Function,
        source_map: Option<SourceLocMap>,
        points: Option<&FaultPoints>,
        names: &dyn Fn(UserExternalName) -> crate::Result<GotTarget>,
    ) -> crate::Result<GuestCodeMap> {
        let mut ctx = cranelift_codegen::Context::for_function(func);
        let compiled = ctx
            .compile(&*self.isa, &mut ControlPlane::default())
            .map_err(|e| crate::MicroliftError::CraneliftError(format!("{:?}", e.inner)))?;
        let start = aligned_end(object);
        object.text.resize(start as usize, 0);
        object.text.extend_from_slice(compiled.code_buffer());
        let map = source_map
            .map(|source_map| GuestCodeMap::from_compiled(compiled, source_map))
            .unwrap_or_default();
        let map = match points.filter(|points| !points.is_empty()) {
            Some(points) => {
                let faults = FaultStates::build(points, compiled, &map);
                map.with_faults(faults)
            }
            None => map,
        };
        let relocs = compiled.buffer.relocs().to_vec();
        Self::relocate(object, start, branches, &ctx.func.params, &relocs, names)?;
        Ok(map)
    }

    fn relocate(
        object: &mut CodeObject,
        start: u32,
        branches: &mut Vec<Branch>,
        params: &FunctionParameters,
        relocs: &[MachReloc],
        names: &dyn Fn(UserExternalName) -> crate::Result<GotTarget>,
    ) -> crate::Result<()> {
        for (index, reloc) in relocs.iter().enumerate() {
            if let Some(kind) = BranchKind::of(reloc.kind)
                && let RelocTarget::ExternalName(ExternalName::User(user)) = &reloc.target
                && let name = &params.user_named_funcs()[*user]
                && name.namespace == 0
            {
                branches.push(Branch {
                    offset: start + reloc.offset,
                    kind,
                    callee: name.index,
                });
                continue;
            }
            let kind = match reloc.kind {
                Reloc::Aarch64AdrGotPage21 => GotRefKind::Aarch64Page21,
                Reloc::Aarch64Ld64GotLo12Nc => GotRefKind::Aarch64Lo12Ld64,
                Reloc::X86GOTPCRel4 => GotRefKind::X86PcRel32,
                Reloc::RiscvGotHi20 => GotRefKind::Riscv64HiLo,
                // The low half of a RISC-V pair names the `auipc`, which the pair's
                // high half patches together with it.
                Reloc::RiscvPCRelLo12I
                    if index > 0
                        && relocs[index - 1].kind == Reloc::RiscvGotHi20
                        && relocs[index - 1].offset + 4 == reloc.offset =>
                {
                    continue;
                }
                other => {
                    return Err(crate::MicroliftError::CraneliftError(format!(
                        "relocation {other:?} is not position-independent"
                    )));
                }
            };
            let RelocTarget::ExternalName(name) = &reloc.target else {
                return Err(crate::MicroliftError::CraneliftError(
                    "a GOT reference to a label".into(),
                ));
            };
            let target = match name {
                ExternalName::User(user) => names(params.user_named_funcs()[*user].clone())?,
                ExternalName::LibCall(libcall) => GotTarget::Host(HostSymbol::libcall(
                    &(cranelift_module::default_libcall_names())(*libcall),
                )),
                other => {
                    return Err(crate::MicroliftError::CraneliftError(format!(
                        "external {other:?} cannot be placed"
                    )));
                }
            };
            let addend = i32::try_from(reloc.addend)
                .map_err(|_| crate::MicroliftError::CraneliftError("GOT addend".into()))?;
            let target = object.target(target);
            object.refs.push(GotRef {
                offset: start + reloc.offset,
                kind,
                target,
                addend,
            });
        }
        Ok(())
    }
}

/// A direct branch from one of a region's functions to another, by namespace-0 index.
struct Branch {
    /// Offset of the instruction's target field in the object.
    offset: u32,
    kind: BranchKind,
    callee: u32,
}

#[derive(Clone, Copy)]
enum BranchKind {
    /// `b`/`bl`: a signed count of instructions in the low 26 bits.
    Aarch64,
    /// A 32-bit displacement from the end of the instruction, which it ends.
    X86,
    /// `auipc` and `jalr`.
    Riscv64,
}

impl BranchKind {
    fn of(reloc: Reloc) -> Option<Self> {
        match reloc {
            Reloc::Arm64Call => Some(Self::Aarch64),
            Reloc::X86CallPCRel4 => Some(Self::X86),
            Reloc::RiscvCallPlt => Some(Self::Riscv64),
            _ => None,
        }
    }
}

impl Branch {
    /// Points the branch at offset `target` of the same `text`.
    fn patch(&self, text: &mut [u8], target: u32) -> crate::Result<()> {
        const IMM26: u32 = (1 << 26) - 1;
        let out_of_range = || super::malformed("a part is out of branch range");
        let at = self.offset as usize;
        let delta = i64::from(target) - i64::from(self.offset);
        let word = match self.kind {
            BranchKind::Aarch64 => {
                let imm = delta >> 2;
                if !(-(1 << 25)..1 << 25).contains(&imm) {
                    return Err(out_of_range());
                }
                let insn = u32::from_le_bytes(text[at..at + 4].try_into().expect("four bytes"));
                insn & !IMM26 | imm as u32 & IMM26
            }
            BranchKind::X86 => i32::try_from(delta - 4).map_err(|_| out_of_range())? as u32,
            BranchKind::Riscv64 => {
                return match super::patch_riscv_pair(&mut text[at..at + 8], delta) {
                    true => Ok(()),
                    false => Err(out_of_range()),
                };
            }
        };
        text[at..at + 4].copy_from_slice(&word.to_le_bytes());
        Ok(())
    }
}

fn aligned_end(object: &CodeObject) -> u32 {
    (object.text.len() as u64).next_multiple_of(TEXT_ALIGN) as u32
}
