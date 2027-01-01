use std::collections::BTreeSet;
use std::ops::Range;

use iced_x86::{Decoder, DecoderOptions, FlowControl, Formatter, Instruction, IntelFormatter};
use static_init::dynamic;

use microlift::arch::ControlFlowKind;
use microlift::arch::aarch64::decode as a64;

use crate::guest::Arch;

/// Ceiling on how many instructions one region may contain, across all of its blocks.
///
/// ```text
/// cap        compiling   worst    progress
/// none          96.2s    21.7s        6044
/// 2048          59.2s     4.2s        6690
/// 1024          33.7s     1.1s        6769
///  512          15.2s     0.3s        6839
/// ```
///
/// Roblox reaches its first frame 8% sooner at 256 than at 1024, and the steady-state
/// loops measured (`tools/unitybench` among them) run no slower: a region boundary is
/// a link cell, and a smaller region is a smaller compile for a worker to finish.
const MAX_REGION_INSTRUCTIONS: usize = 256;

/// How far forward a branch may point and still be followed.
const MAX_FORWARD_BRANCH_DIST: u64 = 4 * 4096;

/// The guest page the zero-byte rule is confined to. See the module note.
const GUEST_PAGE: u64 = 4096;

/// The longest an encoding can be, which is x86-64's. FEX's `MAX_INST_SIZE`.
const MAX_INSTRUCTION_LEN: u64 = 15;

/// What every arm64 encoding is.
pub(crate) const ARM64_INSTRUCTION_LEN: usize = 4;

/// The environment variables this module reads.
pub const CAP_ENV: &str = "ROSEMARY_REGION_CAP";
pub const MULTIBLOCK_ENV: &str = "ROSEMARY_MULTIBLOCK";
pub const FORWARD_ENV: &str = "ROSEMARY_REGION_FORWARD";
pub const MONO_ENV: &str = "ROSEMARY_REGION_MONO";

/// Read a `usize` knob once, falling back to `default`.
fn knob(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

/// The instruction cap in force, which is [`MAX_REGION_INSTRUCTIONS`] unless
/// `ROSEMARY_REGION_CAP` says otherwise.
pub fn max_instructions() -> usize {
    #[dynamic]
    static CAP: usize = match knob(CAP_ENV, MAX_REGION_INSTRUCTIONS) {
        0 => MAX_REGION_INSTRUCTIONS,
        n => n,
    };
    *CAP
}

/// Whether a region may hold more than one basic block. FEX's `FEX_MULTIBLOCK`, on by
/// default there and here.
fn multiblock() -> bool {
    #[dynamic]
    static ON: bool = knob(MULTIBLOCK_ENV, 1) != 0;
    *ON
}

/// How many bytes past its entry a region read out of live memory is decoded from.
///
/// Not a bound the walk proves - forward branches chain - but several times what the
/// instruction cap and the forward limit allow between them, so a region cut short
/// by it is one that would have been cut by the cap anyway. It only shortens the
/// region: the walk treats the window's end as the end of the mapping.
pub fn max_extent() -> u64 {
    (max_instructions() as u64 * MAX_INSTRUCTION_LEN + forward_limit()) * 4
}

/// How far past a region's end its walk can have looked: one branch's reach and one
/// instruction. A copy of live memory that extends this far past the region holds
/// everything that decided it.
pub fn lookahead() -> u64 {
    forward_limit() + MAX_INSTRUCTION_LEN
}

/// How far forward a branch may point and still be followed, in bytes.
/// [`MAX_FORWARD_BRANCH_DIST`] unless `ROSEMARY_REGION_FORWARD` says otherwise.
fn forward_limit() -> u64 {
    #[dynamic]
    static DIST: u64 = knob(FORWARD_ENV, MAX_FORWARD_BRANCH_DIST as usize) as u64;
    *DIST
}

/// Whether the Mono call rule applies in writable executable memory. On by
/// default; see the module note for what it is and why FEX has it.
fn mono_rule() -> bool {
    #[dynamic]
    static ON: bool = knob(MONO_ENV, 1) != 0;
    *ON
}

/// Every knob above, as region selection reads it.
///
/// Part of a code cache's configuration key: a cache built under other knobs holds
/// other regions, which an offline pass must reproduce exactly.
pub fn knobs() -> String {
    format!(
        "cap={} multiblock={} forward={} mono={}",
        max_instructions(),
        multiblock(),
        forward_limit(),
        mono_rule()
    )
}

/// Every instruction of `bytes`, which are code at `start`, as assembly.
pub fn disassemble(bytes: &[u8], start: u64) -> Vec<(u64, String)> {
    match crate::guest::arch() {
        Arch::X86_64 => {
            let mut formatter = IntelFormatter::new();
            microlift::arch::x86_64::decode::decode_region(bytes, start)
                .into_iter()
                .map(|instruction| {
                    let mut text = String::new();
                    formatter.format(&instruction, &mut text);
                    (instruction.ip(), text)
                })
                .collect()
        }
        Arch::Arm64 => {
            let (words, _) = bytes.as_chunks::<{ ARM64_INSTRUCTION_LEN }>();
            (start..)
                .step_by(ARM64_INSTRUCTION_LEN)
                .zip(words)
                .map(|(pc, word)| (pc, describe_arm64(word, pc)))
                .collect()
        }
    }
}

/// One basic block: a run of instructions entered at one address.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DecodedBlock {
    /// Guest addresses the block covers. Ends where its last instruction ends.
    range: Range<u64>,
    /// Every instruction start in it, ascending. Kept because a backward branch
    /// into the block has to be split on the grid or not at all.
    starts: Vec<u64>,
}

/// A region to lift: which bytes are code, and where its instructions begin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    /// The span the blocks live in - the first block's entry to the last one's end.
    /// What the caller slices out of the image to hand the lifter.
    pub range: Range<u64>,
    /// The blocks, ascending and disjoint. Everything in [`range`](Self::range) and not
    /// in one of these is a hole, which the lifter is told about explicitly.
    pub blocks: Vec<Range<u64>>,
    /// Every instruction start in every block, ascending.
    pub starts: Vec<u64>,
    /// Where control can arrive from outside: the address the region was made for, and
    /// the resume point after every call that leaves it.
    pub entries: Vec<u64>,
    /// Where calls the Mono rule ends a block at would return to, ascending. Not part
    /// of the region; whatever comes back there is a region of its own.
    pub returns: Vec<u64>,
}

impl Region {
    /// Whether the region can be entered at `pc`.
    pub fn covers(&self, pc: u64) -> bool {
        self.starts.binary_search(&pc).is_ok()
    }

    /// How many instructions it holds.
    pub fn instructions(&self) -> usize {
        self.starts.len()
    }
}

/// The region to lift so that `pc` can execute.
///
/// `writable` says whether these bytes are memory the guest can write - an executable
/// mapping it asked for rather than an image this runtime loaded.
pub fn region_for(bytes: &[u8], base: u64, pc: u64, writable: bool) -> Option<Region> {
    Walk::new(bytes, base, pc, writable).run()
}

/// The state of one region's decode. A transcription of FEX's `Decoder`
/// members, with the same names where they had good ones.
struct Walk<'a> {
    bytes: &'a [u8],
    base: u64,
    /// One past the last byte of the mapping. FEX's `SectionMaxAddress`.
    limit: u64,
    /// The address the region is being built for. Nothing below it is followed.
    entry_point: u64,
    /// Whether the bytes are memory the guest can write. See the module note.
    writable: bool,

    /// Blocks decoded so far, ascending by entry and disjoint.
    blocks: Vec<DecodedBlock>,
    /// Block entries still to decode, lowest first.
    to_decode: BTreeSet<u64>,
    /// Entries already taken off the worklist, so a target is never queued
    /// twice.
    visited: BTreeSet<u64>,
    /// Targets found while decoding the current block, merged into
    /// [`to_decode`](Self::to_decode) once it finishes - because a block that
    /// turns out to be garbage takes its targets with it.
    current_targets: BTreeSet<u64>,
    /// Where control can arrive from outside. See [`Region::entries`].
    entries: BTreeSet<u64>,
    /// See [`Region::returns`].
    returns: BTreeSet<u64>,
    /// The lowest address the current block must stop before: the next entry on
    /// the worklist, or the next block already decoded, whichever is nearer.
    next_block_start: u64,
    /// Instructions decoded across the whole region.
    total: usize,
    /// The cap, read once.
    max: usize,
    /// Whether the region may hold more than one block. See [`multiblock`].
    multiblock: bool,
    /// How far forward a branch may point. See [`forward_limit`].
    forward: u64,

    decoder: Decode<'a>,
}

/// One instruction, as far as the walk needs to know it.
struct Step {
    next: u64,
    flow: Flow,
}

/// Where control goes after an instruction.
#[derive(Clone, Copy)]
enum Flow {
    Next,
    /// A call, with its target if that is constant.
    Call(Option<u64>),
    Conditional(u64),
    Jump(u64),
    /// A return, an indirect jump, an exception. Nothing further is reachable without
    /// running the program, which is the JIT's job.
    Leaves,
}

/// Decodes the guest's instructions.
enum Decode<'a> {
    X86_64(Decoder<'a>, Instruction),
    Arm64(&'a [u8]),
}

impl<'a> Decode<'a> {
    fn new(bytes: &'a [u8], base: u64) -> Self {
        match crate::guest::arch() {
            Arch::X86_64 => Decode::X86_64(
                Decoder::with_ip(64, bytes, base, DecoderOptions::NONE),
                Instruction::default(),
            ),
            Arch::Arm64 => Decode::Arm64(bytes),
        }
    }

    /// The instruction at `at`, which is `offset` bytes in. `None` if nothing decodes.
    fn step(&mut self, offset: usize, at: u64) -> Option<Step> {
        match self {
            Decode::X86_64(decoder, instr) => {
                decoder.set_position(offset).ok()?;
                decoder.set_ip(at);
                decoder.decode_out(instr);
                let flow = match instr.flow_control() {
                    _ if instr.is_invalid() => return None,
                    FlowControl::Next => Flow::Next,
                    FlowControl::Call => Flow::Call(Some(instr.near_branch_target())),
                    FlowControl::IndirectCall => Flow::Call(None),
                    FlowControl::ConditionalBranch => Flow::Conditional(instr.near_branch_target()),
                    FlowControl::UnconditionalBranch => Flow::Jump(instr.near_branch_target()),
                    _ => Flow::Leaves,
                };
                Some(Step {
                    next: instr.next_ip(),
                    flow,
                })
            }
            Decode::Arm64(bytes) => {
                let instr = a64::decode_one(&bytes[offset..], at)?;
                if a64::is_invalid(&instr) {
                    return None;
                }
                let flow = a64::control_flow(&instr);
                let target = flow.static_targets.first().copied();
                let flow = match (flow.kind, target) {
                    (ControlFlowKind::Fallthrough, _) => Flow::Next,
                    (ControlFlowKind::Call { static_target }, _) => Flow::Call(static_target),
                    (ControlFlowKind::CondBranch, Some(target)) => Flow::Conditional(target),
                    (ControlFlowKind::DirectBranch, Some(target)) => Flow::Jump(target),
                    _ => Flow::Leaves,
                };
                Some(Step {
                    next: a64::instr_next_ip(&instr),
                    flow,
                })
            }
        }
    }

    /// How many zero bytes say that nobody has written an instruction here.
    fn unwritten(&self) -> &'static [u8] {
        match self {
            Decode::X86_64(..) => &[0; 2],
            // The low half of a real instruction can be zero.
            Decode::Arm64(_) => &[0; 4],
        }
    }
}

/// The arm64 instruction `word` at `pc`, for a diagnostic.
pub fn describe_arm64(word: &[u8], pc: u64) -> String {
    match a64::decode_one(word, pc) {
        Some(instr) => instr.inst.to_string(),
        None => format!("{word:02x?}"),
    }
}

impl<'a> Walk<'a> {
    fn new(bytes: &'a [u8], base: u64, pc: u64, writable: bool) -> Self {
        Walk {
            bytes,
            base,
            limit: base.saturating_add(bytes.len() as u64),
            entry_point: pc,
            writable,
            blocks: Vec::new(),
            to_decode: BTreeSet::from([pc]),
            visited: BTreeSet::new(),
            current_targets: BTreeSet::new(),
            entries: BTreeSet::from([pc]),
            returns: BTreeSet::new(),
            next_block_start: u64::MAX,
            total: 0,
            max: max_instructions(),
            multiblock: multiblock(),
            forward: forward_limit(),
            decoder: Decode::new(bytes, base),
        }
    }

    /// FEX's `DecodeInstructionsAtEntry`.
    fn run(mut self) -> Option<Region> {
        if self.entry_point < self.base || self.entry_point >= self.limit {
            return None;
        }

        // The first block off the worklist is the one the region was made for,
        // and it is the only one whose bytes have to be code.
        let mut entry_block = true;
        let mut budget_spent = false;

        while !budget_spent {
            let Some(&rip) = self.to_decode.iter().next() else {
                break;
            };
            self.to_decode.remove(&rip);
            self.visited.insert(rip);

            // Where this block must stop: the nearest thing already claimed.
            let succ = self.blocks.partition_point(|b| b.range.start < rip);
            self.next_block_start = self
                .to_decode
                .iter()
                .next()
                .copied()
                .unwrap_or(u64::MAX)
                .min(self.blocks.get(succ).map_or(u64::MAX, |b| b.range.start))
                .min(self.limit);

            // Inserted before it is decoded, so a backward branch discovered
            // *within* this block can split it. FEX does the same.
            self.blocks.insert(
                succ,
                DecodedBlock {
                    range: rip..rip,
                    starts: Vec::new(),
                },
            );

            budget_spent = self.decode_block(succ, entry_block);

            // A block that decoded nothing is not a block.
            if self.blocks[succ].starts.is_empty() {
                self.blocks.remove(succ);
            } else {
                self.to_decode.append(&mut self.current_targets);
            }
            self.current_targets.clear();
            entry_block = false;
        }

        self.finish()
    }

    /// Decode one block, in place at `idx`. Returns whether the instruction
    /// budget ran out, which ends the whole region rather than this block.
    fn decode_block(&mut self, idx: usize, entry_block: bool) -> bool {
        let entry = self.blocks[idx].range.start;
        let mut at = entry;
        loop {
            // Zeros are memory nobody has written.
            if !(entry_block && at == entry) && self.is_zero_run(at) {
                break;
            }
            let Some(off) = self.offset_of(at) else { break };
            let Some(Step { next, flow }) = self.decoder.step(off, at) else {
                if entry_block {
                    // The bytes the region was made for are not code. Nothing
                    // to salvage and nothing to hide.
                    break;
                }
                // Anywhere else this is a mispredicted edge - an embedded jump
                // table read as instructions, a `call`'s inline argument, the
                // cold side of a branch into padding.
                self.total -= self.blocks[idx].starts.len();
                self.blocks[idx].starts.clear();
                self.blocks[idx].range.end = entry;
                return false;
            };

            // The instruction would run into a block that is already claimed,
            // so it belongs to whoever claimed it.
            if next > self.next_block_start {
                break;
            }

            self.total += 1;
            self.blocks[idx].starts.push(at);
            self.blocks[idx].range.end = next;

            if self.total >= self.max {
                return true;
            }

            if !self.can_continue(flow, next) {
                self.branch_targets(flow, next);
                break;
            }
            at = next;
        }
        false
    }

    /// Whether the block continues past the instruction just decoded. FEX's
    /// `InstCanContinue`.
    fn can_continue(&self, flow: Flow, next: u64) -> bool {
        // Otherwise straight into the next block.
        next != self.next_block_start
            && match flow {
                Flow::Next => true,
                // A call to the very next instruction is not a call.
                Flow::Call(target) => target == Some(next),
                _ => false,
            }
    }

    /// Queue whatever the block's terminator reaches. FEX's
    /// `BranchTargetInMultiblockRange`.
    fn branch_targets(&mut self, flow: Flow, next: u64) {
        if !self.multiblock {
            return;
        }
        let (target, conditional) = match flow {
            Flow::Call(_) => {
                // The callee is a region of its own - following it would inline
                // the program into one translation unit.
                if self.writable && mono_rule() {
                    self.returns.insert(next);
                } else {
                    self.add_branch_target(next, next);
                    self.entries.insert(next);
                }
                return;
            }
            Flow::Conditional(target) => (target, true),
            Flow::Jump(target) => (target, false),
            Flow::Next | Flow::Leaves => return,
        };

        if conditional {
            // The not-taken edge is code whatever the taken one turns out to be.
            self.add_branch_target(next, next);
        }

        // The two bounds that keep a region local; see the module note.
        let forward_limit = next.saturating_add(self.forward).min(self.limit);
        if target >= self.entry_point && target < forward_limit {
            self.add_branch_target(target, next);
        }
    }

    /// Queue `target` as a block entry. FEX's `AddBranchTarget`.
    fn add_branch_target(&mut self, target: u64, after: u64) {
        if self.visited.contains(&target) {
            return;
        }
        let succ = self.blocks.partition_point(|b| b.range.start < target);
        if let Some(prev) = succ.checked_sub(1)
            && self.blocks[prev].range.end > target
        {
            // The target is inside a block already decoded.
            if let Ok(i) = self.blocks[prev].starts.binary_search(&target)
                && i != 0
            {
                let tail = self.blocks[prev].starts.split_off(i);
                let end = self.blocks[prev].range.end;
                self.blocks[prev].range.end = target;
                self.blocks.insert(
                    succ,
                    DecodedBlock {
                        range: target..end,
                        starts: tail,
                    },
                );
            }
            // Split or not, the bytes at `target` have been dealt with.
            self.visited.insert(target);
            return;
        }

        self.current_targets.insert(target);
        // A target the current block would otherwise decode straight through is
        // where the current block has to stop.
        if target >= after && target < self.next_block_start {
            self.next_block_start = target;
        }
    }

    /// Whether the bytes at `at` are zero and can be judged.
    ///
    /// The condition is that a whole maximal instruction starting here stays within one
    /// page, which is FEX declining to call bytes garbage when it cannot see all of the
    /// encoding they might belong to.
    fn is_zero_run(&self, at: u64) -> bool {
        let last = at.saturating_add(MAX_INSTRUCTION_LEN);
        if at / GUEST_PAGE != last / GUEST_PAGE {
            return false;
        }
        let Some(off) = self.offset_of(at) else {
            return false;
        };
        let unwritten = self.decoder.unwritten();
        self.bytes.get(off..off + unwritten.len()) == Some(unwritten)
    }

    /// `at` as an index into `bytes`, if it is in them.
    fn offset_of(&self, at: u64) -> Option<usize> {
        if at < self.base || at >= self.limit {
            return None;
        }
        usize::try_from(at - self.base).ok()
    }

    /// Assemble what the walk found, or `None` if it found nothing.
    fn finish(mut self) -> Option<Region> {
        self.blocks.retain(|b| !b.starts.is_empty());
        let first = self.blocks.first()?.range.start;
        let last = self.blocks.last()?.range.end;

        let starts: Vec<u64> = self
            .blocks
            .iter()
            .flat_map(|b| b.starts.iter())
            .copied()
            .collect();
        debug_assert!(starts.windows(2).all(|w| w[0] < w[1]), "blocks overlap");
        // A region has to be enterable at the address it was made for, or the
        // run loop asks for the same `pc` forever.
        debug_assert_eq!(first, self.entry_point);

        let mut entries: Vec<u64> = self.entries.into_iter().collect();
        entries.retain(|e| starts.binary_search(e).is_ok());

        // A call cut off by the instruction cap, or one whose return lands in a block
        // of this region, needs nothing of its own.
        let returns: Vec<u64> = self
            .returns
            .into_iter()
            .filter(|r| starts.binary_search(r).is_err())
            .collect();

        Some(Region {
            range: first..last,
            blocks: self.blocks.into_iter().map(|b| b.range).collect(),
            starts,
            entries,
            returns,
        })
    }
}

#[cfg(test)]
// A `Vec<Range<u64>>` holding one range is what a one-block region *is*, so
// clippy's suggestion to read it as an iterator of addresses is exactly wrong
// here.
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    const BASE: u64 = 0x1_0000;

    fn region(bytes: &[u8], pc: u64) -> Option<Region> {
        region_for(bytes, BASE, pc, false)
    }

    /// The region as the lifter sees it: which bytes are code.
    fn blocks(bytes: &[u8], pc: u64) -> Option<Vec<Range<u64>>> {
        region(bytes, pc).map(|r| r.blocks)
    }

    #[test]
    fn a_straight_line_function_is_one_block_ending_at_its_ret() {
        // xor eax, eax ; ret ; (padding: int3)
        let code = [0x31, 0xC0, 0xC3, 0xCC, 0xCC];
        assert_eq!(blocks(&code, BASE), Some(vec![BASE..BASE + 3]));
    }

    /// The defining difference from the old walk, and the reason for the whole
    /// redesign: a hole does not end the region, it is a hole.
    #[test]
    fn a_forward_branch_over_a_hole_keeps_what_is_past_the_hole() {
        // jmp +2 ; two bytes never reached ; xor eax,eax ; ret
        let code = [0xEB, 0x02, 0xFF, 0xFF, 0x31, 0xC0, 0xC3];
        let r = region(&code, BASE).unwrap();
        assert_eq!(
            r.blocks,
            vec![BASE..BASE + 2, BASE + 4..BASE + 7],
            "the un-walked bytes are a hole between two blocks"
        );
        assert_eq!(r.range, BASE..BASE + 7);
        assert_eq!(r.starts, vec![BASE, BASE + 4, BASE + 6]);
    }

    #[test]
    fn a_conditional_branch_follows_both_edges() {
        // je +1 ; nop ; ret
        let code = [0x74, 0x01, 0x90, 0xC3];
        let r = region(&code, BASE).unwrap();
        // Three blocks: the branch, its fallthrough `nop`, and the `ret` both
        // edges reach.
        assert_eq!(
            r.blocks,
            vec![BASE..BASE + 2, BASE + 2..BASE + 3, BASE + 3..BASE + 4]
        );
        assert_eq!(r.starts, vec![BASE, BASE + 2, BASE + 3]);
    }

    /// An embedded jump table is unreachable as an instruction, so it is not in
    /// any block - and unlike before, the case bodies past it still are.
    #[test]
    fn an_embedded_jump_table_is_a_hole_and_not_the_end() {
        // je +6 ; jmp rax ; four bytes of table ; ret
        let code = [0x74, 0x06, 0xFF, 0xE0, 0x00, 0x00, 0x00, 0x00, 0xC3];
        let r = region(&code, BASE).unwrap();
        assert_eq!(
            r.blocks,
            vec![BASE..BASE + 2, BASE + 2..BASE + 4, BASE + 8..BASE + 9],
            "the table is neither decoded nor an end"
        );
    }

    #[test]
    fn a_call_does_not_pull_in_its_callee_but_does_resume_after_it() {
        // call +1 ; ret ; ret   - the callee at BASE+6 is someone else's region.
        let code = [0xE8, 0x01, 0x00, 0x00, 0x00, 0xC3, 0xC3];
        let r = region(&code, BASE).unwrap();
        assert_eq!(r.blocks, vec![BASE..BASE + 5, BASE + 5..BASE + 6]);
        assert!(
            r.entries.contains(&(BASE + 5)),
            "the resume point is where control arrives from outside"
        );
        assert!(r.entries.contains(&BASE));
    }

    /// FEX's Mono rule. See the module note.
    #[test]
    fn in_writable_memory_a_call_ends_the_block() {
        // call +1 ; then eight bytes of inline argument that decode as nonsense.
        let code = [0xE8, 0x01, 0x00, 0x00, 0x00, 0x8E, 0xDA, 0x11, 0x22];
        let r = region_for(&code, BASE, BASE, true).unwrap();
        assert_eq!(r.blocks, vec![BASE..BASE + 5]);
        assert!(!r.entries.contains(&(BASE + 5)));
        assert_eq!(
            r.returns,
            vec![BASE + 5],
            "where the call would come back to"
        );

        // The same bytes in an image: the resume point is followed, because
        // almost every call does return to it.
        let r = region_for(&code, BASE, BASE, false).unwrap();
        assert!(r.entries.contains(&(BASE + 5)));
    }

    /// A backward branch into the middle of a block splits it, so the target is
    /// an entry of this region rather than the start of a second translation of
    /// the same bytes.
    #[test]
    fn a_backward_branch_splits_the_block_it_lands_in() {
        // xor eax,eax ; nop ; dec eax ; jne -3 (to BASE+2) ; ret
        let code = [0x31, 0xC0, 0x90, 0xFF, 0xC8, 0x75, 0xFB, 0xC3];
        let r = region(&code, BASE).unwrap();
        assert_eq!(
            r.blocks,
            vec![BASE..BASE + 2, BASE + 2..BASE + 7, BASE + 7..BASE + 8],
            "the loop head is a block of its own"
        );
        assert_eq!(r.starts, vec![BASE, BASE + 2, BASE + 3, BASE + 5, BASE + 7]);
    }

    /// And a branch into the *middle of an instruction* is not a split: those
    /// bytes mean something else read from there, so the edge leaves the region.
    #[test]
    fn a_branch_off_the_instruction_grid_is_not_a_split() {
        // mov eax, imm32 ; jmp -4, landing inside the immediate.
        let code = [0xB8, 0x01, 0x00, 0x00, 0x00, 0xEB, 0xFA, 0xC3];
        let r = region(&code, BASE).unwrap();
        assert_eq!(r.blocks, vec![BASE..BASE + 7]);
        assert!(!r.covers(BASE + 3));
    }

    #[test]
    fn a_backward_jump_loop_terminates() {
        // A tight infinite loop: `jmp -2`. The walk must not be one.
        let code = [0xEB, 0xFE];
        assert_eq!(blocks(&code, BASE), Some(vec![BASE..BASE + 2]));
    }

    #[test]
    fn nothing_before_the_entry_is_followed() {
        // ret ; jmp -3 (back to BASE, which is below the entry at BASE+1)
        let code = [0xC3, 0xEB, 0xFD];
        let r = region(&code, BASE + 1).unwrap();
        assert_eq!(r.blocks, vec![BASE + 1..BASE + 3]);
        assert_eq!(r.range.start, BASE + 1);
    }

    #[test]
    fn a_branch_further_than_the_forward_limit_is_not_followed() {
        // jmp rel32, past MAX_FORWARD_BRANCH_DIST.
        let far = MAX_FORWARD_BRANCH_DIST as u32 + 16;
        let mut code = vec![0xE9];
        code.extend_from_slice(&far.to_le_bytes());
        code.resize(far as usize + 32, 0x90);
        code.push(0xC3);
        let r = region(&code, BASE).unwrap();
        assert_eq!(
            r.blocks,
            vec![BASE..BASE + 5],
            "a distant branch leaves the region rather than stretching it"
        );
    }

    #[test]
    fn an_address_outside_the_image_has_no_region() {
        let code = [0xC3];
        assert_eq!(blocks(&code, BASE + 64), None);
        assert_eq!(blocks(&code, BASE - 1), None);
    }

    #[test]
    fn undecodable_bytes_at_the_entry_yield_nothing() {
        let code = [0x0F, 0xFF];
        assert_eq!(blocks(&code, BASE), None);
    }

    /// The rule that makes a mispredicted edge free. Only the entry block's
    /// bytes have to be code.
    #[test]
    fn a_non_entry_block_that_will_not_decode_is_dropped() {
        // je +2 ; ret ; 0f ff - the taken edge is garbage, the region is not.
        let code = [0x74, 0x01, 0xC3, 0x0F, 0xFF];
        let r = region(&code, BASE).unwrap();
        assert_eq!(r.blocks, vec![BASE..BASE + 2, BASE + 2..BASE + 3]);
        assert_eq!(r.instructions(), 2);
    }

    #[test]
    fn a_run_of_zeros_ends_a_block_rather_than_decoding_forever() {
        // `00 00` is `add byte ptr [rax], al`, so a walk through zero-filled
        // memory never stops on its own.
        let mut code = vec![0x48, 0x83, 0xEC, 0x08]; // sub rsp, 8
        code.extend(std::iter::repeat_n(0u8, 64));
        assert_eq!(
            blocks(&code, BASE),
            Some(vec![BASE..BASE + 4]),
            "the region must stop where the written code does"
        );
    }

    /// The exemption that keeps the walk making progress: a region always holds
    /// the instruction it was made for, even if that instruction is two zeros.
    #[test]
    fn the_entry_instruction_is_exempt_from_the_zero_rule() {
        let code = [0u8; 32];
        let r = region(&code, BASE).unwrap();
        assert_eq!(r.blocks, vec![BASE..BASE + 2]);
        assert!(r.covers(BASE));
    }

    #[test]
    fn a_zero_byte_inside_a_real_instruction_is_not_the_end() {
        // The rule is about a run of zeros where an instruction would start,
        // not about zero bytes - an immediate is full of them.
        let code = [0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3];
        assert_eq!(blocks(&code, BASE), Some(vec![BASE..BASE + 6]));
    }

    #[test]
    fn a_long_run_of_code_stops_at_the_instruction_cap() {
        let cap = max_instructions();
        let code = vec![0x90u8; cap * 2];
        let r = region(&code, BASE).unwrap();
        assert_eq!(r.instructions(), cap);
        assert_eq!(r.range, BASE..BASE + cap as u64);

        // And an entry past the cap gets a region of its own that covers it,
        // which is what makes capping safe.
        let later = BASE + cap as u64 + 7;
        let r = region(&code, later).unwrap();
        assert_eq!(r.range.start, later);
        assert!(r.covers(later));
    }

    /// Blocks never overlap, whatever order the worklist reaches them in: a
    /// block stops in front of one already claimed.
    #[test]
    fn two_blocks_never_claim_the_same_byte() {
        // je +4 ; nop ; nop ; nop ; nop ; ret - the taken edge lands inside the
        // fallthrough run, so the fallthrough block must stop there.
        let code = [0x74, 0x04, 0x90, 0x90, 0x90, 0x90, 0xC3];
        let r = region(&code, BASE).unwrap();
        let mut sorted = r.blocks.clone();
        sorted.sort_by_key(|b| b.start);
        assert_eq!(r.blocks, sorted);
        assert!(
            r.blocks.windows(2).all(|w| w[0].end <= w[1].start),
            "{:#x?} overlap",
            r.blocks
        );
        assert!(r.covers(BASE + 6));
    }

    #[test]
    fn coverage_is_the_instruction_grid_and_not_the_range() {
        // nop ; mov eax, imm32 ; ret - the four immediate bytes are inside the
        // region and are not addresses it can be entered at.
        let code = [0x90, 0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3];
        let r = region(&code, BASE).unwrap();
        assert_eq!(r.range, BASE..BASE + 7);
        assert_eq!(r.starts, vec![BASE, BASE + 1, BASE + 6]);
        assert!(r.covers(BASE + 6));
        assert!(
            !r.covers(BASE + 3),
            "an immediate byte is not an instruction"
        );
    }
}
