"""Microlift's x86-64 guest context and the types around it, as plain data.

Mirrors `src/arch/x86_64/context.rs`, `core/exit.rs`, `core/link.rs` and `core/callret.rs` at the Microlift
revision in `Cargo.lock`; offsets follow `#[repr(C)]`. Independent of Binary Ninja so the layout can be
checked with plain Python.
"""

import struct
from dataclasses import dataclass
from typing import Dict, List, Optional, Sequence, Tuple, Union


@dataclass(frozen=True)
class Int:
    size: int
    signed: bool = False


@dataclass(frozen=True)
class Float:
    size: int


@dataclass(frozen=True)
class Named:
    """A struct, union or enum defined in `TYPES` or `ENUMS`."""

    name: str


@dataclass(frozen=True)
class Pointer:
    # None is `void*`.
    target: Optional["Spec"] = None


@dataclass(frozen=True)
class FunctionPointer:
    """`void (*)(params...)`."""

    params: Tuple[Tuple["Spec", str], ...]


@dataclass(frozen=True)
class Array:
    element: "Spec"
    count: int


Spec = Union[Int, Float, Named, Pointer, FunctionPointer, Array]


@dataclass(frozen=True)
class Field:
    name: str
    spec: Spec
    # Overrides the natural alignment, as `Align16` does for `xmm`.
    align: Optional[int] = None


@dataclass(frozen=True)
class Aggregate:
    fields: Tuple[Field, ...]
    union: bool = False
    align: Optional[int] = None


@dataclass(frozen=True)
class Enum:
    size: int
    members: Tuple[Tuple[str, int], ...]


U8, U16, U32, U64 = Int(1), Int(2), Int(4), Int(8)
POINTER_SIZE = 8

REGISTER_CONTEXT = "RegisterContext"
LINK_ENTRY = "BlockLinkEntry"
XMM_REGISTER = "XmmRegister"

GPR_NAMES = (
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi",
    "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15",
)  # fmt: skip
XMM_COUNT = 16
X87_COUNT = 8

ENUMS: Dict[str, Enum] = {
    # Discriminants 2 and 4 are retired upstream and must not be reused.
    "ExitReason": Enum(
        4,
        (
            ("ExitNone", 0),
            ("ExitReturn", 1),
            ("ExitUnknownJump", 3),
            ("ExitInvalidInstruction", 5),
            ("ExitImportedFunctionCall", 6),
            ("ExitIndirectCall", 7),
            ("ExitUd2", 8),
            ("ExitBreakpoint", 9),
            ("ExitCpuid", 10),
            ("ExitXgetbv", 11),
            ("ExitInterrupt", 12),
            ("ExitPortInput", 13),
            ("ExitPortOutput", 14),
            ("ExitRdtsc", 15),
            ("ExitDivideError", 16),
        ),
    ),
    # `ControlHeader::exit_code` for `ExitUnknownJump` only, so `exit_code` itself stays an integer.
    "TransferKind": Enum(
        4,
        (
            ("TransferUnknown", 0),
            ("TransferDirectJump", 1),
            ("TransferIndirectJump", 2),
            ("TransferConditionalJump", 3),
            ("TransferReturn", 4),
            ("TransferDirectCall", 5),
            ("TransferRegionTail", 6),
            ("TransferNoResumePoint", 7),
            ("TransferIndirectCall", 8),
            ("TransferSuperseded", 9),
        ),
    ),
}

EXIT_REASON = "ExitReason"
TRANSFER_KIND = "TransferKind"


def enum_member(enum: str, value: int) -> Optional[str]:
    return next((name for name, v in ENUMS[enum].members if v == value), None)


def _exit(name: str) -> int:
    return next(v for n, v in ENUMS[EXIT_REASON].members if n == name)


EXIT_UNKNOWN_JUMP = _exit("ExitUnknownJump")
EXIT_INTERRUPT = _exit("ExitInterrupt")
EXIT_PORT_IO = (_exit("ExitPortInput"), _exit("ExitPortOutput"))


@dataclass(frozen=True)
class ExitCode:
    """What `ControlHeader::exit_code` means under one exit reason."""

    text: str
    # The enum the constant is a member of, if any.
    enum: Optional[str] = None


def describe_exit_code(reason: int, code: int) -> Optional[ExitCode]:
    if reason == EXIT_UNKNOWN_JUMP:
        name = enum_member(TRANSFER_KIND, code)
        return ExitCode(name, TRANSFER_KIND) if name else None
    if reason == EXIT_INTERRUPT:
        return ExitCode(f"vector {code:#x}")
    if reason in EXIT_PORT_IO:
        return ExitCode(f"{code}-byte elements")
    return None


_CTX = Pointer(Named(REGISTER_CONTEXT))

TYPES: Dict[str, Aggregate] = {
    LINK_ENTRY: Aggregate(
        (
            Field("guest_pc", U64),
            Field("code", Pointer()),
            Field("image_base", U64),
            Field("reserved", U64),
        )
    ),
    "CallRetEntry": Aggregate((Field("guest_pc", U64), Field("cell", Pointer(Named(LINK_ENTRY))))),
    "ControlHeader": Aggregate(
        (
            Field("exit_reason", Named("ExitReason")),
            Field("exit_code", U32),
            Field("imported_function_va", U64),
            Field("image_base", U64),
        )
    ),
    "X86_64Callbacks": Aggregate(
        (
            Field("handle_syscall", FunctionPointer(((_CTX, "ctx"),))),
            Field("interpreter_fallback", FunctionPointer(((_CTX, "ctx"), (U64, "num_instructions")))),
        )
    ),
    # Upstream stores each XMM as `[lo_64, hi_64]`; the other views are for reading lane-wise code.
    XMM_REGISTER: Aggregate(
        (
            Field("q", Array(U64, 2)),
            Field("d", Array(U32, 4)),
            Field("w", Array(U16, 8)),
            Field("b", Array(U8, 16)),
            Field("pd", Array(Float(8), 2)),
            Field("ps", Array(Float(4), 4)),
        ),
        union=True,
    ),
    # FXSAVE `_st[i]`: an `[u64; 2]` whose second word holds only the sign and exponent.
    "X87Register": Aggregate((Field("mantissa", U64), Field("sign_exp", U16), Field("reserved", Array(U16, 3)))),
    REGISTER_CONTEXT: Aggregate(
        tuple(Field(name, U64) for name in GPR_NAMES)
        + (
            Field("rip", U64),
            Field("callbacks", Named("X86_64Callbacks")),
            Field("link_table", Pointer(Named(LINK_ENTRY))),
            Field("cf", U8),
            # A byte whose parity is PF, not PF itself.
            Field("pf_src", U8),
            # A byte whose bit 4 is AF.
            Field("af_src", U8),
            Field("zf", U8),
            Field("sf", U8),
            Field("of", U8),
            Field("df", U8),
            Field("control", Named("ControlHeader")),
            Field("xmm", Array(Named(XMM_REGISTER), XMM_COUNT), align=16),
            Field("fs_base", U64),
            Field("gs_base", U64),
            Field("fpr", Array(Named("X87Register"), X87_COUNT)),
            Field("fpu_top", U16),
            Field("fpu_sw", U16),
            Field("fpu_cw", U16),
            Field("fpu_tag", U16),
            Field("mxcsr", U32),
            Field("cs", U16),
            Field("ss", U16),
            Field("ds", U16),
            Field("es", U16),
            Field("fs", U16),
            Field("gs", U16),
            Field("link_hit", U64),
            Field("callret_base", Pointer(Named("CallRetEntry"))),
            Field("callret_off", U64),
            Field("host_frame_depth", U32),
            Field("_pad_host_frame", U32),
            Field("side_stack", U64),
            Field("matched_returns", U64),
            Field("missed_returns", U64),
            Field("host_fp_control", U64),
        ),
        # `Align16` on `xmm` raises the whole struct's alignment.
        align=16,
    ),
}


def _align_up(value: int, to: int) -> int:
    return (value + to - 1) // to * to


def size_align(spec: Spec) -> Tuple[int, int]:
    if isinstance(spec, (Int, Float)):
        return spec.size, spec.size
    if isinstance(spec, (Pointer, FunctionPointer)):
        return POINTER_SIZE, POINTER_SIZE
    if isinstance(spec, Array):
        size, align = size_align(spec.element)
        return size * spec.count, align
    if spec.name in ENUMS:
        size = ENUMS[spec.name].size
        return size, size
    layout = layout_of(spec.name)
    return layout.size, layout.align


@dataclass(frozen=True)
class Layout:
    offsets: Tuple[Tuple[Field, int], ...]
    size: int
    align: int


def layout_of(name: str, *, native_fp: bool = True) -> Layout:
    aggregate = TYPES[name]
    fields = aggregate.fields
    if name == REGISTER_CONTEXT and not native_fp:
        fields = fields[:-1]
    offsets = []
    end = 0
    align = aggregate.align or 1
    for field in fields:
        size, natural = size_align(field.spec)
        field_align = field.align or natural
        offset = 0 if aggregate.union else _align_up(end, field_align)
        offsets.append((field, offset))
        end = max(end, offset + size)
        align = max(align, field_align)
    return Layout(tuple(offsets), _align_up(end, align), align)


def offset_of(name: str, field: str) -> int:
    return next(offset for f, offset in layout_of(name).offsets if f.name == field)


def control_offset(field: str) -> int:
    """Offset of a `ControlHeader` field from the start of `RegisterContext`."""
    return offset_of(REGISTER_CONTEXT, "control") + offset_of("ControlHeader", field)


def guest_register_at(offset: int, size: int) -> Optional[str]:
    """The guest register a `size`-byte load from `RegisterContext + offset` reads, if it is a whole one."""
    if size == 8 and offset % 8 == 0 and offset < len(GPR_NAMES) * 8:
        return GPR_NAMES[offset // 8]
    xmm = offset_of(REGISTER_CONTEXT, "xmm")
    if size == 16 and (offset - xmm) % 16 == 0 and 0 <= offset - xmm < XMM_COUNT * 16:
        return f"xmm{(offset - xmm) // 16}"
    return None


# AArch64 encodings an entry thunk is made of: frame setup, context spills and reloads, loads of
# guest registers from the context, and the GOT load of the body it calls.
_LDR_X_UIMM = (0xFFC00000, 0xF9400000)  # ldr Xt, [Xn, #imm12 * 8]
_LDR_W_UIMM = (0xFFC00000, 0xB9400000)  # ldr Wt, [Xn, #imm12 * 4]
_LDR_Q_UIMM = (0xFFC00000, 0x3DC00000)  # ldr Qt, [Xn, #imm12 * 16]
_LDUR_X = (0xFFE00C00, 0xF8400000)  # ldur Xt, [Xn, #simm9]
_STR_X_UIMM = (0xFFC00000, 0xF9000000)  # str Xt, [Xn, #imm12 * 8]
_STUR_X = (0xFFE00C00, 0xF8000000)  # stur Xt, [Xn, #simm9]
_STORE_PAIR = (0x3A400000, 0x28000000)  # stp, any size, any addressing
_LDRB_UIMM = (0xFFC00000, 0x39400000)  # ldrb Wt, [Xn, #imm12]
_UXTB = (0xFFFFFC00, 0x53001C00)  # uxtb Wd, Wn
_ORR_SHIFTED = (0x7F200000, 0x2A000000)  # orr Rd, Rn, Rm, shift #amount
_MOVZ = (0x7F800000, 0x52800000)  # movz Rd, #imm16, lsl #hw
_CBZ_CBNZ = (0x7E000000, 0x34000000)  # cbz/cbnz Rt, label
_CMP_X = (0xFF20001F, 0xEB00001F)  # cmp Xn, Xm (subs xzr, Xn, Xm)
_B_COND = (0xFF000010, 0x54000000)  # b.cond label
_LOGICAL_IMM = (0x1F800000, 0x12000000)  # and/orr/eor/ands immediate
_UBFM = (0x7F800000, 0x53000000)  # includes lsl/lsr immediate
_MRS_FP = (0xFFFFFFC0, 0xD53B4400)  # mrs Xt, FPCR/FPSR
_MSR_FP = (0xFFFFFFC0, 0xD51B4400)  # msr FPCR/FPSR, Xt
_ZR = 31
_ADD_SUB_X_IMM = (0xBF800000, 0x91000000)  # add/sub Xd, Xn, #imm
_ADRP = (0x9F000000, 0x90000000)  # adrp Xd, page
_BLR = (0xFFFFFC1F, 0xD63F0000)
_RET = 0xD65F03C0
_ADRP_IMM = 0x60FFFFE0
_LDR_IMM12 = 0x003FFC00
_SP = 31
# `extern "C"`: the host passes the context as the first argument.
_AARCH64_HOST_CTX = 0
# Tail conventions reserve these GPRs even when the thunk uses them as temporaries.
_TAIL_RESERVED = frozenset((0, 1, 8, 16, 17, 18, 21, 29, 30, 31))
_CTX_VALUE = "ctx"
_ThunkValue = Union[str, int, frozenset]

# Microlift `x86_64::lazy_flags`: with flags pinned, a thunk entering with the context's flags
# packs them into the operation form `Op::Explicit`: `kc` holds CF, `a` the other flag bytes,
# lowest first, and `b` is zero.
_KC_FLAGS = frozenset(("cf",))
_A_FLAGS = frozenset(("pf_src", "af_src", "zf", "sf", "of"))
LAZY_KC, LAZY_A, LAZY_B = "lazy_kc", "lazy_a", "lazy_b"
# Microlift `core::pin`: with lazy vectors, the last argument says whether v0-v15 hold guest state.
VECTORS_LIVE = "vectors_live"


@dataclass(frozen=True)
class PinnedSlot:
    register: str
    guest: str
    vector: bool


@dataclass(frozen=True)
class PinnedAbi:
    """How an AArch64 entry thunk calls its body: the context register and each pinned guest register."""

    context: str
    slots: Tuple[PinnedSlot, ...]


def _matches(word: int, encoding: Tuple[int, int]) -> bool:
    return word & encoding[0] == encoding[1]


def _simm9(word: int) -> int:
    value = (word >> 12) & 0x1FF
    return value - 0x200 if value & 0x100 else value


def _flag_bytes() -> Dict[int, str]:
    return {offset_of(REGISTER_CONTEXT, name): name for name in _KC_FLAGS | _A_FLAGS}


def _vectors_live_register(words: Sequence[int]) -> Optional[int]:
    """The register the thunk tests, after the call, to learn whether the body left guest vectors
    in v0-v15: the body returns its arguments in place, so it is the argument's register too."""
    for word in words:
        if word == _RET:
            return None
        if _matches(word, _CBZ_CBNZ):
            return word & 0x1F
    return None


def _lazy_slots(flags: Dict[int, frozenset], zeros: set, after: Sequence[int]) -> Optional[List[PinnedSlot]]:
    """Names the lazy flag and live-vector arguments, or None when the registers the thunk
    built do not have the shape Microlift gives them."""
    if not flags and not zeros:
        return []
    kc = [r for r, f in flags.items() if f == _KC_FLAGS]
    a = [r for r, f in flags.items() if f == _A_FLAGS]
    live = _vectors_live_register(after)
    if live is not None and live not in zeros:
        return None
    b = sorted(zeros - {live})
    # Other registers may still hold single flag bytes, left over from packing `a`.
    if len(kc) != 1 or len(a) != 1 or len(b) != 1:
        return None
    named = [(kc[0], LAZY_KC), (a[0], LAZY_A), (b[0], LAZY_B)]
    if live is not None:
        named.append((live, VECTORS_LIVE))
    return [PinnedSlot(f"x{r}", name, False) for r, name in named]


def _decode_thunk(words: Sequence[int]) -> Optional[Tuple[PinnedAbi, List[int], int]]:
    """The thunk's ABI, the index of every GOT load (`adrp`, then `ldr` through the same register)
    on the way to its `blr`, and the index just past the `blr`."""
    # GPRs and stack slots may hold the context, a guest GPR, packed flags, or zero.
    registers: Dict[int, _ThunkValue] = {_AARCH64_HOST_CTX: _CTX_VALUE}
    spills: Dict[int, _ThunkValue] = {}
    slots: Dict[str, PinnedSlot] = {}
    flag_bytes = _flag_bytes()
    got_loads: List[int] = []
    reload = None

    def write(register: int, value: Optional[_ThunkValue] = None) -> None:
        nonlocal reload
        if register == reload:
            reload = None
        registers.pop(register, None)
        if value is not None and register != _ZR:
            registers[register] = value

    index = 0
    while index < len(words):
        word = words[index]
        index += 1
        if word == _RET:
            return None
        if _matches(word, _BLR):
            # The body takes the context in the register it was last reloaded into.
            if reload is None:
                return None
            callee = (word >> 5) & 0x1F
            args = {r: value for r, value in registers.items() if r not in _TAIL_RESERVED and r != callee}
            flags = {r: value for r, value in args.items() if isinstance(value, frozenset)}
            zeros = {r for r, value in args.items() if value == 0}
            lazy = _lazy_slots(flags, zeros, words[index:])
            if lazy is None:
                return None
            # Lazy arguments follow the guest GPRs. Higher registers can still hold scratch copies.
            end = int(lazy[0].register[1:]) if lazy else _ZR
            gprs = tuple(
                PinnedSlot(f"x{r}", value, False)
                for r, value in sorted(args.items())
                if r < end and isinstance(value, str) and value != _CTX_VALUE
            )
            if len({slot.guest for slot in gprs}) != len(gprs):
                return None
            return PinnedAbi(f"x{reload}", gprs + tuple(slots.values()) + tuple(lazy)), got_loads, index
        rn, rt = (word >> 5) & 0x1F, word & 0x1F
        rm, shift = (word >> 16) & 0x1F, (word >> 10) & 0x3F
        if _matches(word, _B_COND):
            # A region with one part checks the PC against its own address first; the fallthrough
            # refuses entry and returns, so the body is called on the taken side.
            offset = (word >> 5) & 0x7FFFF
            if offset & 0x40000 or offset == 0:
                return None
            index += offset - 1
        elif _matches(word, _CMP_X) or _matches(word, _MSR_FP):
            pass
        elif _matches(word, _LDR_X_UIMM) or _matches(word, _LDUR_X):
            offset = ((word >> 10) & 0xFFF) * 8 if _matches(word, _LDR_X_UIMM) else _simm9(word)
            value = None
            if rn == _SP:
                value = spills.get(offset)
            elif registers.get(rn) == _CTX_VALUE:
                value = guest_register_at(offset, 8)
            write(rt, value)
            if value == _CTX_VALUE:
                reload = rt
        elif _matches(word, _LDR_Q_UIMM):
            slots.pop(f"q{rt}", None)
            if registers.get(rn) == _CTX_VALUE:
                guest = guest_register_at(((word >> 10) & 0xFFF) * 16, 16)
                if guest is not None:
                    slots[f"q{rt}"] = PinnedSlot(f"q{rt}", guest, True)
        elif _matches(word, _STR_X_UIMM) or _matches(word, _STUR_X):
            if rn == _SP:
                offset = ((word >> 10) & 0xFFF) * 8 if _matches(word, _STR_X_UIMM) else _simm9(word)
                if rt in registers:
                    spills[offset] = registers[rt]
                else:
                    spills.pop(offset, None)
        elif _matches(word, _LDRB_UIMM):
            field = flag_bytes.get((word >> 10) & 0xFFF) if registers.get(rn) == _CTX_VALUE else None
            write(rt, frozenset((field,)) if field is not None else None)
        elif _matches(word, _UXTB):
            source = registers.get(rn)
            write(rt, source if isinstance(source, frozenset) and len(source) == 1 else None)
        elif _matches(word, _ORR_SHIFTED):
            if rn == _ZR and shift == 0 and (word >> 22) & 3 == 0:
                # A 32-bit copy does not preserve a guest GPR, context pointer, or packed flags.
                source = 0 if rm == _ZR else registers.get(rm)
                wide = word >> 31
                small = source == 0 or (isinstance(source, frozenset) and len(source) == 1)
                write(rt, source if wide or small else None)
            else:
                # FP control is assembled with ORR too, from operands that do not hold flags.
                left, right = registers.get(rn), registers.get(rm)
                packed = left | right if isinstance(left, frozenset) and isinstance(right, frozenset) else None
                write(rt, packed)
        elif _matches(word, _MOVZ):
            write(rt, 0 if (word >> 5) & 0xFFFF == 0 else None)
        elif any(_matches(word, encoding) for encoding in (_LDR_W_UIMM, _LOGICAL_IMM, _UBFM, _MRS_FP)):
            # MXCSR and host FP registers are scratch values for ABI inference.
            write(rt)
        elif _matches(word, _STORE_PAIR):
            # Callee-saved registers; a context spilled this way is not followed, so the thunk is rejected.
            pass
        elif _matches(word, _ADD_SUB_X_IMM):
            if rt != _SP:
                write(rt)
        elif _matches(word, _ADRP):
            write(rt)
            following = words[index] if index < len(words) else 0
            if _matches(following, _LDR_X_UIMM) and (following >> 5) & 0x1F == rt:
                got_loads.append(index - 1)
        else:
            return None
    return None


def decode_aarch64_thunk(text: bytes, entry: int) -> Optional[PinnedAbi]:
    """Reads the pinned ABI off an entry thunk: the guest registers it loads from the incoming
    context, wherever it spills and reloads that context, and the register it reloads the context
    into right before calling the body.

    None when the code does not have that shape, or uses an instruction this does not model, so
    callers type nothing rather than guess.
    """
    end = entry + (len(text) - entry) // 4 * 4
    words = struct.unpack_from(f"<{(end - entry) // 4}I", text, entry)
    decoded = _decode_thunk(words)
    return decoded[0] if decoded else None


class ThunkDecoder:
    """`decode_aarch64_thunk` for many thunks. Thunks of one image differ only in what their GOT
    loads point at, so each shape is decoded once and later thunks are matched against it by bytes
    with the GOT loads' immediates masked."""

    MAX_SHAPES = 16

    def __init__(self) -> None:
        # (the bytes through the call, the GOT loads' offsets, their words with immediates cleared, ABI)
        self._shapes: List[Tuple[bytes, Tuple[int, ...], Tuple[int, ...], PinnedAbi]] = []

    @staticmethod
    def _masked(thunk: bytes, at: int) -> Tuple[int, int]:
        page, load = struct.unpack_from("<II", thunk, at)
        return page & ~_ADRP_IMM, load & ~_LDR_IMM12

    def _match(self, thunk: bytes) -> Optional[PinnedAbi]:
        for shape, holes, masked, abi in self._shapes:
            if len(thunk) < len(shape):
                continue
            previous = 0
            for at in holes:
                if thunk[previous:at] != shape[previous:at]:
                    break
                previous = at + 8
            else:
                if thunk[previous : len(shape)] == shape[previous:] and all(
                    self._masked(thunk, at) == masked[2 * i : 2 * i + 2] for i, at in enumerate(holes)
                ):
                    return abi
        return None

    def decode(self, thunk: bytes) -> Optional[PinnedAbi]:
        abi = self._match(thunk)
        if abi is not None:
            return abi
        words = struct.unpack_from(f"<{len(thunk) // 4}I", thunk)
        decoded = _decode_thunk(words)
        if decoded is None:
            return None
        abi, got_loads, end = decoded
        if got_loads and len(self._shapes) < self.MAX_SHAPES:
            holes = tuple(4 * i for i in got_loads)
            masked = tuple(w for at in holes for w in self._masked(thunk, at))
            self._shapes.append((thunk[: 4 * end], holes, masked, abi))
        return abi
