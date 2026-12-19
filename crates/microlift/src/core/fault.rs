//! Guest register state at the host instructions that may fault.
//!
//! A guest instruction that faults on x86-64 reports the registers as they were before it.
//! Before each instruction that may touch memory, the lift notes which SSA value holds each
//! context field ([`Recorder`]); each value gets a Cranelift value label of its own number.
//! Once compiled, the label ranges say where each value is at every trapping host
//! instruction ([`FaultStates`]), and a host that catches the fault rebuilds the fields from
//! the interrupted host registers and frame.
//!
//! A value the code no longer holds is computed from ones it does where its definition is a
//! pure integer, bitwise or lane operation ([`Node::Op`]). Anything else is [`Recovered::Unknown`]: a value no
//! later instruction reads, mostly.

use std::collections::HashMap;

use cranelift_codegen::ir::{
    Endianness, Function, InstructionData, Opcode, Type, Value, ValueDef, ValueLabel,
    ValueLabelAssignments, ValueLabelStart,
};
use cranelift_codegen::{CompiledCode, LabelValueLoc, RegClass, ValueLabelsRanges};

use crate::core::srcloc::GuestCodeMap;

/// A context field: its byte offset and width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Field {
    pub offset: u32,
    pub bytes: u8,
}

/// The most fields a state holds; the x86-64 register file has 55.
pub const MAX_FIELDS: usize = 64;

/// How many operations a value may be computed through.
const MAX_DEPTH: u32 = 8;

/// [`Change::source`] for a field the context already holds.
const CONTEXT: u32 = u32::MAX;
/// [`Change::source`] for a field nothing says.
const UNKNOWN: u32 = u32::MAX - 1;

/// Where the interrupted host code keeps a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Location {
    /// An integer register, by hardware encoding.
    Int(u8),
    /// A floating-point or vector register, by hardware encoding.
    Vector(u8),
    /// Bytes at this offset from the canonical frame address.
    Frame(i32),
}

/// A pure integer operation a value was defined by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Op {
    Iadd,
    Isub,
    Imul,
    Band,
    Bor,
    Bxor,
    Ishl,
    Ushr,
    Sshr,
    Uextend,
    Sextend,
    Ireduce,
    /// Reinterpreted bits, `bits` wide.
    Bitcast,
    /// The operands as the low and high halves of 128 bits.
    Concat,
    /// The operand in lane 0 of a vector whose other lanes are zero; `from` is the lane width.
    ScalarToVector,
    /// The operand in every lane; `from` is the lane width.
    Splat,
    /// `args[0]` with lane `from`, `bits` wide, replaced by `args[1]`.
    InsertLane,
    /// Lane `from`, `bits` wide, of the operand.
    ExtractLane,
}

/// Every [`Op`], in the order its discriminant numbers it.
const OPS: [Op; 18] = [
    Op::Iadd,
    Op::Isub,
    Op::Imul,
    Op::Band,
    Op::Bor,
    Op::Bxor,
    Op::Ishl,
    Op::Ushr,
    Op::Sshr,
    Op::Uextend,
    Op::Sextend,
    Op::Ireduce,
    Op::Bitcast,
    Op::Concat,
    Op::ScalarToVector,
    Op::Splat,
    Op::InsertLane,
    Op::ExtractLane,
];

/// [`FaultStates::encode`]'s tag for each kind of [`Node`].
const NODE_INT: u8 = 0;
const NODE_VECTOR: u8 = 1;
const NODE_FRAME: u8 = 2;
const NODE_CONST: u8 = 3;
const NODE_OP: u8 = 4;

/// How to get a value from the interrupted host state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Node {
    At(Location),
    Const(u64),
    /// `op` over earlier nodes (`args[1]` repeats `args[0]` for unary operations):
    /// `bits` wide, from operands `from` bits wide, unless [`Op`] says otherwise.
    Op {
        op: Op,
        bits: u8,
        from: u8,
        args: [u32; 2],
    },
}

/// What a host gets back for one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovered {
    /// The field's value, in the low [`Field::bytes`] bytes.
    Value(u128),
    /// The context already holds it.
    Context,
    /// Nothing says.
    Unknown,
}

/// The interrupted host state, as a fault handler reads it.
pub trait HostState {
    fn int(&self, index: u8) -> u64;
    fn vector(&self, index: u8) -> u128;
    /// Sixteen bytes at `offset` from the canonical frame address, or `None` if unreadable.
    ///
    /// Cranelift's frame pointer is 16 bytes below the CFA on both aarch64 and x86-64.
    fn frame(&self, offset: i32) -> Option<u128>;
}

#[derive(Debug, Clone, Copy)]
enum Origin {
    Context,
    Unknown,
    Value(Value),
}

#[derive(Debug, Clone, Copy)]
enum Recipe {
    Const(u64),
    /// A vector constant, built from two [`Node::Const`]s.
    Wide(u128),
    Op {
        op: Op,
        bits: u8,
        from: u8,
        args: [Value; 2],
    },
}

/// What a lift noted, collected until [`Recorder::finish`].
#[derive(Debug, Default)]
pub struct Recorder {
    fields: Vec<Field>,
    points: Vec<(u64, Vec<Value>)>,
}

impl Recorder {
    /// The guest's state before the instruction at `guest_va`, as `(field, value)`, in the
    /// same field order every time.
    pub fn note(&mut self, guest_va: u64, state: Vec<(Field, Value)>) {
        let state = &state[..state.len().min(MAX_FIELDS)];
        if self.fields.is_empty() {
            self.fields = state.iter().map(|&(field, _)| field).collect();
        }
        debug_assert!(
            state
                .iter()
                .map(|&(field, _)| field)
                .eq(self.fields.iter().copied())
        );
        self.points
            .push((guest_va, state.iter().map(|&(_, v)| v).collect()));
    }

    /// Label what the points need in `func`, which no IR pass changes after this.
    pub fn finish(self, func: &mut Function) -> FaultPoints {
        if self.points.is_empty() {
            return FaultPoints::default();
        }
        let ctx = func
            .layout
            .entry_block()
            .and_then(|block| func.dfg.block_params(block).first().copied());
        let mut recipes = HashMap::new();
        let mut labelled = Vec::new();
        let points = self
            .points
            .into_iter()
            .map(|(guest_va, values)| {
                let origins = values
                    .into_iter()
                    .zip(&self.fields)
                    .map(|(value, &field)| {
                        let value = func.dfg.resolve_aliases(value);
                        let origin = origin(func, ctx, field, value);
                        if let Origin::Value(value) = origin {
                            collect(func, value, 0, &mut recipes, &mut labelled);
                        }
                        origin
                    })
                    .collect();
                (guest_va, origins)
            })
            .collect();
        label(func, labelled);
        FaultPoints {
            fields: self.fields,
            points,
            recipes,
        }
    }
}

fn origin(func: &Function, ctx: Option<Value>, field: Field, value: Value) -> Origin {
    match func.dfg.value_def(value) {
        ValueDef::Param(..) if !func.dfg.value_is_attached(value) => Origin::Unknown,
        ValueDef::Result(inst, _)
            if is_context_load(func, ctx, field, &func.dfg.insts[inst])
                && func.dfg.value_type(value).bytes() == u32::from(field.bytes) =>
        {
            Origin::Context
        }
        _ => Origin::Value(value),
    }
}

/// A reload of `field` itself: the context holds the value until a sync stores the
/// variable over it, and a sync stores what the variable holds.
fn is_context_load(
    func: &Function,
    ctx: Option<Value>,
    field: Field,
    data: &InstructionData,
) -> bool {
    match *data {
        InstructionData::Load {
            opcode: Opcode::Load,
            arg,
            offset,
            ..
        } => {
            Some(func.dfg.resolve_aliases(arg)) == ctx
                && i64::from(i32::from(offset)) == i64::from(field.offset)
        }
        _ => false,
    }
}

/// Note `value` for a label and, where it is a pure operation, how to compute it.
fn collect(
    func: &Function,
    value: Value,
    depth: u32,
    recipes: &mut HashMap<Value, Option<Recipe>>,
    labelled: &mut Vec<Value>,
) {
    if recipes.contains_key(&value) {
        return;
    }
    let recipe = recipe(func, value);
    recipes.insert(value, recipe);
    if !matches!(recipe, Some(Recipe::Const(_) | Recipe::Wide(_))) {
        labelled.push(value);
    }
    let Some(Recipe::Op { args, .. }) = recipe else {
        return;
    };
    if depth >= MAX_DEPTH {
        return;
    }
    for arg in args {
        collect(func, arg, depth + 1, recipes, labelled);
    }
}

fn int_bits(ty: Type) -> Option<u8> {
    (ty.is_int() && ty.bits() <= 64).then(|| ty.bits() as u8)
}

/// The width of a value a recipe can hold: an integer, a float or a vector.
fn value_bits(ty: Type) -> Option<u8> {
    (ty.bits() <= 128 && (ty.is_int() || ty.is_float() || ty.is_vector())).then(|| ty.bits() as u8)
}

fn recipe(func: &Function, value: Value) -> Option<Recipe> {
    let ValueDef::Result(inst, 0) = func.dfg.value_def(value) else {
        return None;
    };
    let ty = func.dfg.value_type(value);
    let bits = value_bits(ty)?;
    let resolve = |v: Value| func.dfg.resolve_aliases(v);
    let width = |v: Value| int_bits(func.dfg.value_type(v));
    let any_width = |v: Value| value_bits(func.dfg.value_type(v));
    let op = |op, from, args| {
        Some(Recipe::Op {
            op,
            bits,
            from,
            args,
        })
    };
    let unary = |op_of, from, arg| op(op_of, from, [resolve(arg), resolve(arg)]);
    let lane_bits = ty.lane_bits() as u8;
    match func.dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } if bits <= 64 => Some(Recipe::Const(imm.bits() as u64 & mask(bits))),
        InstructionData::UnaryIeee32 {
            opcode: Opcode::F32const,
            imm,
        } => Some(Recipe::Const(imm.bits().into())),
        InstructionData::UnaryIeee64 {
            opcode: Opcode::F64const,
            imm,
        } => Some(Recipe::Const(imm.bits())),
        InstructionData::UnaryConst {
            opcode: Opcode::Vconst,
            constant_handle,
        } => {
            let bytes = func.dfg.constants.get(constant_handle).as_slice();
            let bytes: [u8; 16] = bytes.try_into().ok()?;
            Some(Recipe::Wide(u128::from_le_bytes(bytes)))
        }
        InstructionData::Unary { opcode, arg } => match opcode {
            Opcode::Uextend => unary(Op::Uextend, width(arg)?, arg),
            Opcode::Sextend => unary(Op::Sextend, width(arg)?, arg),
            Opcode::Ireduce => unary(Op::Ireduce, width(arg)?, arg),
            Opcode::ScalarToVector => unary(Op::ScalarToVector, any_width(arg)?, arg),
            Opcode::Splat => unary(Op::Splat, any_width(arg)?, arg),
            _ => None,
        },
        // Little-endian only: a big-endian one reorders lanes.
        InstructionData::LoadNoOffset {
            opcode: Opcode::Bitcast,
            arg,
            flags,
        } if func.dfg.mem_flags[flags].endianness(Endianness::Little) == Endianness::Little
            && any_width(arg) == Some(bits) =>
        {
            unary(Op::Bitcast, bits, arg)
        }
        InstructionData::TernaryImm8 {
            opcode: Opcode::Insertlane,
            args,
            imm,
        } => Some(Recipe::Op {
            op: Op::InsertLane,
            bits: lane_bits,
            from: imm,
            args: [resolve(args[0]), resolve(args[1])],
        }),
        InstructionData::BinaryImm8 {
            opcode: Opcode::Extractlane,
            arg,
            imm,
        } => Some(Recipe::Op {
            op: Op::ExtractLane,
            bits,
            from: imm,
            args: [resolve(arg), resolve(arg)],
        }),
        InstructionData::Binary { opcode, args } => {
            let op_of = binary(opcode)?;
            // Bitwise operations are the same on any width; the rest only on scalars.
            let bitwise = matches!(op_of, Op::Band | Op::Bor | Op::Bxor);
            match bitwise {
                true => (any_width(args[0])? == bits).then_some(())?,
                false => {
                    int_bits(ty)?;
                    width(args[0])?;
                    width(args[1])?;
                }
            }
            op(op_of, bits, [resolve(args[0]), resolve(args[1])])
        }
        _ => None,
    }
}

fn binary(opcode: Opcode) -> Option<Op> {
    Some(match opcode {
        Opcode::Iadd => Op::Iadd,
        Opcode::Isub => Op::Isub,
        Opcode::Imul => Op::Imul,
        Opcode::Band => Op::Band,
        Opcode::Bor => Op::Bor,
        Opcode::Bxor => Op::Bxor,
        Opcode::Ishl => Op::Ishl,
        Opcode::Ushr => Op::Ushr,
        Opcode::Sshr => Op::Sshr,
        _ => return None,
    })
}

/// Give each of `values` a label of its own number.
fn label(func: &mut Function, values: Vec<Value>) {
    func.dfg.collect_debug_info();
    let Some(labels) = func.dfg.values_labels.as_mut() else {
        return;
    };
    for value in values {
        let start = ValueLabelStart {
            from: Default::default(),
            label: ValueLabel::from_u32(value.as_u32()),
        };
        match labels
            .entry(value)
            .or_insert_with(|| ValueLabelAssignments::Starts(Vec::new()))
        {
            ValueLabelAssignments::Starts(starts) => starts.push(start),
            ValueLabelAssignments::Alias { .. } => {}
        }
    }
}

/// What [`Recorder::finish`] left for reading compiled code against.
#[derive(Debug, Clone, Default)]
pub struct FaultPoints {
    fields: Vec<Field>,
    points: Vec<(u64, Vec<Origin>)>,
    recipes: HashMap<Value, Option<Recipe>>,
}

impl FaultPoints {
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// One trapping host instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct Site {
    offset: u32,
    guest_va: u64,
    /// One past this site's last entry in [`FaultStates::changes`].
    changes_end: u32,
}

/// A field whose source differs from the previous site's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct Change {
    field: u8,
    source: u32,
}

/// The guest state at each trapping instruction of one compiled function.
///
/// Kept as changes from one site to the next, which are few: most values sit still.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FaultStates {
    fields: Vec<Field>,
    nodes: Vec<Node>,
    sites: Vec<Site>,
    changes: Vec<Change>,
}

impl FaultStates {
    /// Read `compiled`, whose function `points` labelled, at each of its traps. Offsets are
    /// function-relative, like `map`'s.
    pub fn build(points: &FaultPoints, compiled: &CompiledCode, map: &GuestCodeMap) -> Self {
        if points.is_empty() {
            return Self::default();
        }
        let mut by_va: HashMap<u64, Vec<usize>> = HashMap::new();
        for (index, (guest_va, _)) in points.points.iter().enumerate() {
            by_va.entry(*guest_va).or_default().push(index);
        }
        let mut offsets: Vec<u32> = compiled.buffer.traps().iter().map(|t| t.offset).collect();
        offsets.sort_unstable();
        offsets.dedup();

        let mut builder = Builder {
            points,
            ranges: &compiled.value_labels_ranges,
            states: Self {
                fields: points.fields.clone(),
                ..Self::default()
            },
            interned: HashMap::new(),
        };
        let mut current = vec![UNKNOWN; points.fields.len()];
        for offset in offsets {
            let Some(guest_va) = map.lookup(offset) else {
                continue;
            };
            let Some(candidates) = by_va.get(&guest_va) else {
                continue;
            };
            // The same instruction lifted twice: take whichever copy this code is.
            let sources = candidates
                .iter()
                .map(|&index| builder.sources(index, offset))
                .max_by_key(|sources| sources.iter().filter(|&&s| s != UNKNOWN).count())
                .expect("at least one candidate");
            builder
                .states
                .push_site(&mut current, offset, guest_va, &sources);
        }
        builder.states
    }

    /// Add `other`'s sites, `shift` bytes further on, for functions laid out one after
    /// another. Both must describe the same fields.
    pub fn append(&mut self, other: &FaultStates, shift: u32) {
        if other.is_empty() {
            return;
        }
        if self.fields.is_empty() {
            self.fields = other.fields.clone();
        }
        debug_assert_eq!(self.fields, other.fields);
        let base = self.nodes.len() as u32;
        let moved = |source: u32| match source {
            CONTEXT | UNKNOWN => source,
            node => node + base,
        };
        self.nodes
            .extend(other.nodes.iter().map(|&node| match node {
                Node::Op {
                    op,
                    bits,
                    from,
                    args,
                } => Node::Op {
                    op,
                    bits,
                    from,
                    args: args.map(moved),
                },
                node => node,
            }));
        let mut current = self.sources_after(self.sites.len());
        let mut theirs = vec![UNKNOWN; other.fields.len()];
        let mut start = 0;
        for site in &other.sites {
            for change in &other.changes[start..site.changes_end as usize] {
                theirs[change.field as usize] = moved(change.source);
            }
            start = site.changes_end as usize;
            self.push_site(&mut current, site.offset + shift, site.guest_va, &theirs);
        }
    }

    /// Record a site whose fields are `sources`, as changes from `current`.
    fn push_site(&mut self, current: &mut [u32], offset: u32, guest_va: u64, sources: &[u32]) {
        for (field, (&now, was)) in sources.iter().zip(current.iter_mut()).enumerate() {
            if now != *was {
                self.changes.push(Change {
                    field: field as u8,
                    source: now,
                });
                *was = now;
            }
        }
        self.sites.push(Site {
            offset,
            guest_va,
            changes_end: self.changes.len() as u32,
        });
    }

    /// Each field's source once the first `sites` sites have been read.
    fn sources_after(&self, sites: usize) -> Vec<u32> {
        let mut sources = vec![UNKNOWN; self.fields.len()];
        let end = sites
            .checked_sub(1)
            .map_or(0, |last| self.sites[last].changes_end as usize);
        for change in &self.changes[..end] {
            sources[change.field as usize] = change.source;
        }
        sources
    }

    pub fn is_empty(&self) -> bool {
        self.sites.is_empty()
    }

    /// Heap bytes held, for a host's budget.
    pub fn heap_bytes(&self) -> usize {
        self.fields.len() * size_of::<Field>()
            + self.nodes.len() * size_of::<Node>()
            + self.sites.len() * size_of::<Site>()
            + self.changes.len() * size_of::<Change>()
    }

    /// The same states for guest code `slide` bytes from where it was lifted.
    pub fn slid(&self, slide: u64) -> Self {
        let mut states = self.clone();
        for site in &mut states.sites {
            site.guest_va = site.guest_va.wrapping_add(slide);
        }
        states
    }

    /// Append to `out`, with guest addresses counted from `base`.
    pub(crate) fn encode(&self, base: u64, out: &mut Vec<u8>) {
        use crate::image::varint::{put, put_signed};
        put(out, self.fields.len() as u64);
        let mut previous = 0i64;
        for field in &self.fields {
            put_signed(out, i64::from(field.offset) - previous);
            out.push(field.bytes);
            previous = i64::from(field.offset);
        }
        put(out, self.nodes.len() as u64);
        for (index, node) in self.nodes.iter().enumerate() {
            match *node {
                Node::At(Location::Int(reg)) => out.extend([NODE_INT, reg]),
                Node::At(Location::Vector(reg)) => out.extend([NODE_VECTOR, reg]),
                Node::At(Location::Frame(offset)) => {
                    out.push(NODE_FRAME);
                    put_signed(out, offset.into());
                }
                Node::Const(value) => {
                    out.push(NODE_CONST);
                    put(out, value);
                }
                Node::Op {
                    op,
                    bits,
                    from,
                    args,
                } => {
                    out.extend([NODE_OP, op as u8, bits, from]);
                    // Operands are earlier nodes, and usually recent ones.
                    for arg in args {
                        put(out, (index as u32 - arg).into());
                    }
                }
            }
        }
        put(out, self.sites.len() as u64);
        let (mut offset, mut guest_va, mut changes) = (0, base, 0);
        for site in &self.sites {
            put(out, (site.offset - offset).into());
            put_signed(out, site.guest_va.wrapping_sub(guest_va) as i64);
            put(out, (site.changes_end - changes).into());
            for change in &self.changes[changes as usize..site.changes_end as usize] {
                out.push(change.field);
                put(
                    out,
                    match change.source {
                        CONTEXT => 0,
                        UNKNOWN => 1,
                        node => u64::from(node) + 2,
                    },
                );
            }
            (offset, guest_va, changes) = (site.offset, site.guest_va, site.changes_end);
        }
    }

    /// Read back what [`encode`](Self::encode) wrote.
    pub(crate) fn decode(r: &mut crate::image::varint::Reader, base: u64) -> crate::Result<Self> {
        use crate::image::malformed;
        let mut states = Self::default();
        let mut offset = 0i64;
        for _ in 0..r.count()? {
            offset += r.get_signed()?;
            states.fields.push(Field {
                offset: u32::try_from(offset).map_err(|_| malformed("bad fault field"))?,
                bytes: r.byte()?,
            });
        }
        if states.fields.len() > MAX_FIELDS {
            return Err(malformed("too many fault fields"));
        }
        for index in 0..r.count()? as u32 {
            let node = match r.byte()? {
                NODE_INT => Node::At(Location::Int(r.byte()?)),
                NODE_VECTOR => Node::At(Location::Vector(r.byte()?)),
                NODE_FRAME => Node::At(Location::Frame(
                    i32::try_from(r.get_signed()?).map_err(|_| malformed("bad frame offset"))?,
                )),
                NODE_CONST => Node::Const(r.get()?),
                NODE_OP => {
                    let op = *OPS
                        .get(usize::from(r.byte()?))
                        .ok_or_else(|| malformed("unknown fault operation"))?;
                    let (bits, from) = (r.byte()?, r.byte()?);
                    let mut args = [0; 2];
                    for arg in &mut args {
                        *arg = index
                            .checked_sub(r.get_u32()?)
                            .filter(|&a| a < index)
                            .ok_or_else(|| malformed("a fault node names a later one"))?;
                    }
                    Node::Op {
                        op,
                        bits,
                        from,
                        args,
                    }
                }
                _ => return Err(malformed("unknown fault node")),
            };
            states.nodes.push(node);
        }
        let (mut offset, mut guest_va, mut changes) = (0u32, base, 0u32);
        for _ in 0..r.count()? {
            offset = offset
                .checked_add(r.get_u32()?)
                .ok_or_else(|| malformed("bad fault site"))?;
            guest_va = guest_va.wrapping_add_signed(r.get_signed()?);
            changes = changes
                .checked_add(r.get_u32()?)
                .ok_or_else(|| malformed("bad fault site"))?;
            while (states.changes.len() as u32) < changes {
                let field = r.byte()?;
                let source = match r.get()? {
                    0 => CONTEXT,
                    1 => UNKNOWN,
                    node => u32::try_from(node - 2)
                        .ok()
                        .filter(|&n| (n as usize) < states.nodes.len())
                        .ok_or_else(|| malformed("a fault change names no node"))?,
                };
                if usize::from(field) >= states.fields.len() {
                    return Err(malformed("a fault change names no field"));
                }
                states.changes.push(Change { field, source });
            }
            states.sites.push(Site {
                offset,
                guest_va,
                changes_end: changes,
            });
        }
        Ok(states)
    }

    /// Rebuild the guest state before the instruction a fault at function-relative `offset`
    /// interrupted: `each` field's value, then that instruction's address. `None` if no
    /// trapping instruction is there. Allocates nothing.
    pub fn recover(
        &self,
        offset: u32,
        host: &impl HostState,
        mut each: impl FnMut(Field, Recovered),
    ) -> Option<u64> {
        let site = self
            .sites
            .binary_search_by_key(&offset, |site| site.offset)
            .ok()?;
        let site = self.sites[site];
        let mut sources = [UNKNOWN; MAX_FIELDS];
        for change in &self.changes[..site.changes_end as usize] {
            sources[change.field as usize] = change.source;
        }
        for (&field, &source) in self.fields.iter().zip(&sources) {
            let recovered = match source {
                CONTEXT => Recovered::Context,
                UNKNOWN => Recovered::Unknown,
                node => self
                    .eval(node, host, 0)
                    .map_or(Recovered::Unknown, Recovered::Value),
            };
            each(field, recovered);
        }
        Some(site.guest_va)
    }

    fn eval(&self, node: u32, host: &impl HostState, depth: u32) -> Option<u128> {
        if depth > MAX_DEPTH {
            return None;
        }
        Some(match *self.nodes.get(node as usize)? {
            Node::At(Location::Int(index)) => u128::from(host.int(index)),
            Node::At(Location::Vector(index)) => host.vector(index),
            Node::At(Location::Frame(offset)) => host.frame(offset)?,
            Node::Const(value) => u128::from(value),
            Node::Op {
                op,
                bits,
                from,
                args,
            } => {
                let a = self.eval(args[0], host, depth + 1)?;
                let b = match args[1] == args[0] {
                    true => a,
                    false => self.eval(args[1], host, depth + 1)?,
                };
                apply(op, bits, from, a, b)
            }
        })
    }
}

fn mask(bits: u8) -> u64 {
    match bits {
        64.. => u64::MAX,
        bits => (1 << bits) - 1,
    }
}

fn wide_mask(bits: u8) -> u128 {
    match bits {
        128.. => u128::MAX,
        bits => (1 << bits) - 1,
    }
}

fn sign_extend(value: u64, bits: u8) -> u64 {
    let unused = 64 - u32::from(bits.min(64));
    (((value << unused) as i64) >> unused) as u64
}

fn apply(op: Op, bits: u8, from: u8, a: u128, b: u128) -> u128 {
    match op {
        Op::Bitcast => a & wide_mask(bits),
        Op::Concat => (a & wide_mask(64)) | (b & wide_mask(64)) << 64,
        Op::ScalarToVector => a & wide_mask(from),
        Op::Splat => {
            let lane = a & wide_mask(from);
            (0..128 / u32::from(from.max(1)))
                .fold(0, |all, index| all | lane << (index * u32::from(from)))
        }
        Op::InsertLane => {
            let at = u32::from(from) * u32::from(bits);
            let lane = wide_mask(bits).checked_shl(at).unwrap_or(0);
            (a & !lane) | ((b & wide_mask(bits)).checked_shl(at).unwrap_or(0))
        }
        Op::ExtractLane => {
            let at = u32::from(from) * u32::from(bits);
            a.checked_shr(at).unwrap_or(0) & wide_mask(bits)
        }
        Op::Band => a & b & wide_mask(bits),
        Op::Bor => (a | b) & wide_mask(bits),
        Op::Bxor => (a ^ b) & wide_mask(bits),
        _ => u128::from(apply_scalar(op, bits, from, a as u64, b as u64)),
    }
}

fn apply_scalar(op: Op, bits: u8, from: u8, a: u64, b: u64) -> u64 {
    let (a_in, b_in) = (a & mask(from), b & mask(from));
    let shift = (b_in % u64::from(bits.max(1))) as u32;
    let result = match op {
        Op::Iadd => a_in.wrapping_add(b_in),
        Op::Isub => a_in.wrapping_sub(b_in),
        Op::Imul => a_in.wrapping_mul(b_in),
        Op::Ishl => a_in << shift,
        Op::Ushr => a_in >> shift,
        Op::Sshr => (sign_extend(a_in, from) as i64 >> shift) as u64,
        Op::Uextend => a_in,
        Op::Sextend => sign_extend(a_in, from),
        _ => a,
    };
    result & mask(bits)
}

struct Builder<'a> {
    points: &'a FaultPoints,
    ranges: &'a ValueLabelsRanges,
    states: FaultStates,
    interned: HashMap<Node, u32>,
}

impl Builder<'_> {
    fn sources(&mut self, point: usize, offset: u32) -> Vec<u32> {
        let origins = &self.points.points[point].1;
        origins
            .iter()
            .map(|&origin| match origin {
                Origin::Context => CONTEXT,
                Origin::Unknown => UNKNOWN,
                Origin::Value(value) => self.resolve(value, offset, 0).unwrap_or(UNKNOWN),
            })
            .collect()
    }

    fn resolve(&mut self, value: Value, offset: u32, depth: u32) -> Option<u32> {
        if let Some(at) = self.located(value, offset) {
            return Some(self.intern(Node::At(at)));
        }
        match (*self.points.recipes.get(&value)?)? {
            Recipe::Const(value) => Some(self.intern(Node::Const(value))),
            Recipe::Wide(value) => {
                let low = self.intern(Node::Const(value as u64));
                let high = self.intern(Node::Const((value >> u64::BITS) as u64));
                Some(self.intern(Node::Op {
                    op: Op::Concat,
                    bits: 128,
                    from: 64,
                    args: [low, high],
                }))
            }
            Recipe::Op {
                op,
                bits,
                from,
                args,
            } if depth < MAX_DEPTH => {
                let mut nodes = [0; 2];
                for (node, arg) in nodes.iter_mut().zip(args) {
                    *node = self.resolve(arg, offset, depth + 1)?;
                }
                Some(self.intern(Node::Op {
                    op,
                    bits,
                    from,
                    args: nodes,
                }))
            }
            Recipe::Op { .. } => None,
        }
    }

    fn located(&self, value: Value, offset: u32) -> Option<Location> {
        let ranges = self.ranges.get(&ValueLabel::from_u32(value.as_u32()))?;
        let range = ranges
            .iter()
            .find(|range| range.start <= offset && offset < range.end)?;
        match range.loc {
            LabelValueLoc::Reg(reg) => {
                let real = reg.to_real_reg()?;
                Some(match real.class() {
                    RegClass::Int => Location::Int(real.hw_enc()),
                    RegClass::Float | RegClass::Vector => Location::Vector(real.hw_enc()),
                })
            }
            LabelValueLoc::CFAOffset(offset) => i32::try_from(offset).ok().map(Location::Frame),
        }
    }

    fn intern(&mut self, node: Node) -> u32 {
        *self.interned.entry(node).or_insert_with(|| {
            self.states.nodes.push(node);
            (self.states.nodes.len() - 1) as u32
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_operations_wrap_at_their_width() {
        assert_eq!(apply(Op::Iadd, 32, 32, 0xffff_ffff, 1), 0);
        assert_eq!(
            apply(Op::Sextend, 64, 32, 0x8000_0000, 0),
            0xffff_ffff_8000_0000
        );
        assert_eq!(apply(Op::Uextend, 64, 32, 0x1_8000_0000, 0), 0x8000_0000);
        assert_eq!(apply(Op::Ushr, 32, 32, 0x8000_0000, 33), 0x4000_0000);
        assert_eq!(apply(Op::Sshr, 32, 32, 0x8000_0000, 4), 0xf800_0000);
        assert_eq!(apply(Op::Ireduce, 32, 64, 0x1_2345_6789, 0), 0x2345_6789);
    }

    #[test]
    fn lane_operations_place_and_take_lanes() {
        let vector = 0x4444_3333_2222_1111_u128 << 64 | 0x8888_7777_6666_5555;
        assert_eq!(
            apply(Op::ScalarToVector, 128, 64, u128::MAX, 0),
            u64::MAX.into()
        );
        assert_eq!(
            apply(Op::Splat, 128, 32, 0xabcd, 0),
            0xabcd * 0x1_0000_0001_0000_0001_0000_0001
        );
        assert_eq!(
            apply(Op::InsertLane, 64, 1, vector, 0x99),
            0x99 << 64 | 0x8888_7777_6666_5555
        );
        assert_eq!(apply(Op::ExtractLane, 16, 5, vector, vector), 0x2222);
        assert_eq!(apply(Op::Concat, 128, 64, 1, 2), 2 << 64 | 1);
        assert_eq!(apply(Op::Bxor, 128, 128, vector, vector), 0);
    }

    /// A host whose registers hold their own numbers and whose frame is empty.
    struct Numbered;

    impl HostState for Numbered {
        fn int(&self, index: u8) -> u64 {
            index.into()
        }
        fn vector(&self, index: u8) -> u128 {
            u128::from(index) << 64
        }
        fn frame(&self, _offset: i32) -> Option<u128> {
            None
        }
    }

    fn two_sites() -> FaultStates {
        let field = |offset| Field { offset, bytes: 8 };
        let mut states = FaultStates {
            fields: vec![field(0), field(8), field(16)],
            nodes: vec![
                Node::At(Location::Int(3)),
                Node::Const(5),
                Node::Op {
                    op: Op::Iadd,
                    bits: 64,
                    from: 64,
                    args: [0, 1],
                },
                Node::At(Location::Frame(-24)),
            ],
            ..FaultStates::default()
        };
        let mut current = vec![UNKNOWN; 3];
        states.push_site(&mut current, 0x10, 0x1000, &[0, CONTEXT, UNKNOWN]);
        states.push_site(&mut current, 0x40, 0x1004, &[2, CONTEXT, 3]);
        states
    }

    #[test]
    fn a_later_site_replays_the_changes_before_it() {
        let mut seen = Vec::new();
        let guest_va = two_sites().recover(0x40, &Numbered, |_, value| seen.push(value));
        assert_eq!(guest_va, Some(0x1004));
        assert_eq!(
            seen,
            [Recovered::Value(8), Recovered::Context, Recovered::Unknown]
        );
        assert_eq!(two_sites().recover(0x41, &Numbered, |_, _| ()), None);
    }

    #[test]
    fn fault_states_survive_an_image_round_trip() {
        let states = two_sites();
        let mut bytes = Vec::new();
        states.encode(0x1000, &mut bytes);
        let mut r = crate::image::varint::Reader::new(&bytes);
        assert_eq!(FaultStates::decode(&mut r, 0x1000).unwrap(), states);
        assert!(r.is_empty());
    }

    #[test]
    fn every_operation_is_numbered_by_its_place() {
        for (index, op) in OPS.iter().enumerate() {
            assert_eq!(*op as usize, index);
        }
    }
}
