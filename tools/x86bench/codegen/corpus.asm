; x86bench codegen corpus: short x86-64 sequences whose host translation is counted
; by `x86bench.py codegen` (NASM syntax, 64-bit). Each `;; name | note` starts a
; snippet; a `ret` is appended and excluded from the count.
;
; Notes name the FEX InstructionCountCI test a snippet mirrors, where one does, so
; its expected count can be looked up with `--fex`; the FEX corpus itself is added
; wholesale with that flag. Snippets here cover the shapes the runtime benchmarks
; found slow or that the Roblox report named.

;; add_rr | lazy flags: operands only, nothing computed
add rax, rbx
;; add_then_jcc | fused compare and branch
add rax, rbx
jz .z
inc rcx
.z:
;; cmp_setl | cmp; setl -> cmp; cset
cmp rdi, rsi
setl al
;; cmp_cmov | branch-free select
cmp rdi, rsi
cmovl rax, rdx
;; inc_keeps_cf | inc writes everything but CF
stc
inc rax
adc rbx, 0
;; adc_chain | three-limb add with carry
add rax, r8
adc rbx, r9
adc rcx, r10
;; test_jp | parity flag read (PF is not in NZCV)
test al, al
jp .p
inc rcx
.p:
;; ucomisd_jp | double equality: ucomisd + jne + jp
ucomisd xmm0, xmm1
jne .ne
jp .ne
inc rax
.ne:
;; lahf | all flags into ah
add rax, rbx
lahf
;; pushfq_pop | rflags to a register
pushfq
pop rax
;; shl_cl | shift by cl: count 0 keeps every flag
shl rax, cl
;; shl_imm | immediate shift: flags known at lift time
shl rax, 3
;; rcl_1 | rotate through carry
rcl rax, 1
;; bt_reg | bit test into CF
bt rax, rcx
setc dl

;; load_qword | plain load (TSO: acquire)
mov rax, [rdi]
;; store_qword | plain store (TSO: release)
mov [rdi], rax
;; load_store_copy | the copy-loop body
mov rax, [rsi]
mov [rdi], rax
;; movups_copy | 16-byte copy (vector TSO)
movups xmm0, [rsi]
movups [rdi], xmm0
;; load_disp_32768 | FEX AddressingLimitations: mov rax, qword [rcx + 32768] = 2
mov rax, [rcx + 32768]
;; load_index_scale2 | FEX AddressingLimitations: movzx ebx, byte [rax + rcx*2] = 2
movzx ebx, byte [rax + rcx*2]
;; load_index_scale8 | scaled index folds into ldr
mov rbx, [rax + rcx*8]
;; rmw_add_mem | read-modify-write on memory
add dword [rdi + rcx*4], 1
;; push_pop_pair | FEX MultiInst "push rax, rbx" = 1 (merged stp)
push rax
push rbx
;; prologue_7 | full callee-saved prologue (Roblox report: 14 vs 5)
push rbp
mov rbp, rsp
push r15
push r14
push r13
push r12
push rbx
;; epilogue_6 | matching epilogue
pop rbx
pop r12
pop r13
pop r14
pop r15
pop rbp
;; stack_spill | spill and reload around a value
mov [rsp + 8], rax
mov rax, [rsp + 16]
add rax, [rsp + 8]

;; lock_xadd | atomic fetch-add
lock xadd [rdi], rax
;; lock_cmpxchg | compare and swap
lock cmpxchg [rdi], rcx
;; xchg_mem | implicitly locked exchange
xchg [rdi], rax
;; mfence | full fence
mfence

;; div_narrow_unsigned | FEX MultiInst "unsigned div narrow" = 5
mov rdx, 0
div rcx
;; div_narrow_signed | FEX MultiInst "signed div narrow" = 5
cqo
idiv rcx
;; div_128 | full 128/64 divide
div rcx
;; mul_128 | 64x64 -> 128
mul rcx
;; imul_3op | imul with immediate
imul rax, rbx, 37
;; lea_complex | address arithmetic
lea rax, [rbx + rcx*4 + 12]
;; popcnt | population count
popcnt rax, rbx
;; bsf | bit scan forward (zero input keeps the destination)
bsf rax, rbx
;; tzcnt | trailing zeros
tzcnt rax, rbx
;; lzcnt | leading zeros
lzcnt rax, rbx
;; bswap | byte swap
bswap rax
;; shld_cl | double shift
shld rax, rbx, cl
;; partial_ah | high-byte register write
mov ah, bl
;; partial_al_add | 8-bit add merging into rax
add al, bl
;; partial_ax | 16-bit add merging into rax
add ax, bx
;; movzx_byte | zero extension
movzx eax, byte [rdi]
;; movsx_word | sign extension
movsx rax, word [rdi]

;; rep_movsb_cld | FEX MultiInst "positive rep movsb" = 54
cld
rep movsb
;; rep_stosq_cld | FEX MultiInst "positive rep stosq" = 28
cld
rep stosq
;; rep_movsb_std | backwards copy
std
rep movsb
;; movsb_single | one string move
cld
movsb
;; repne_scasb | strlen
repne scasb
;; repe_cmpsb | memcmp
repe cmpsb

;; addss_twice | FEX MultiInst "adds xmm0, xmm1, xmm2" = 4
addss xmm0, xmm1
addss xmm0, xmm2
;; mulps_addps | packed multiply-add
mulps xmm0, xmm1
addps xmm0, xmm2
;; movaps_copy | register move (Rosetta copies, Cranelift renames)
movaps xmm3, xmm0
addps xmm3, xmm1
;; shufps_bcast | broadcast lane 0
shufps xmm0, xmm0, 0
;; pshufb | byte shuffle (high bit zeroes)
pshufb xmm0, xmm1
;; pmovmskb | byte mask to integer
pmovmskb eax, xmm0
;; pcmpeqb_pmovmskb_bsf | the SSE2 strlen step
pcmpeqb xmm0, xmm1
pmovmskb eax, xmm0
bsf eax, eax
;; packuswb | saturating pack
packuswb xmm0, xmm1
;; pmaddwd | multiply-add pairs
pmaddwd xmm0, xmm1
;; minps | x86 min: second operand on NaN
minps xmm0, xmm1
;; maxsd | scalar max
maxsd xmm0, xmm1
;; cvttsd2si | truncating convert (0x8000000000000000 out of range)
cvttsd2si rax, xmm0
;; cvtsi2sd | integer to double
cvtsi2sd xmm0, rax
;; cvtps2dq | packed convert in the MXCSR mode
cvtps2dq xmm0, xmm1
;; cvttss2si_block | FEX MultiInst "Control - random block using cvtss2si 1" = 13
mov    rcx,rdx
cvttss2si rax,xmm1
add    rax,rcx
mov    qword [rsp],rax
mulss  xmm0,dword [rbp]
xor    ecx,ecx
comiss xmm0,xmm2
;; roundsd_floor | SSE4.1 rounding
roundsd xmm0, xmm1, 1
;; sqrtsd | scalar square root
sqrtsd xmm0, xmm1
;; ldmxcsr | MXCSR write (rounding mode change)
ldmxcsr [rdi]
;; pcmpistri | SSE4.2 string compare (Rosetta: very slow)
pcmpistri xmm0, xmm1, 0
;; crc32_q | SSE4.2 CRC32
crc32 rax, rbx
;; aesenc | one AES round
aesenc xmm0, xmm1
;; pclmulqdq | carry-less multiply
pclmulqdq xmm0, xmm1, 0
;; sha256rnds2_pair | FEX Peephole "sha256rnds2 + pshufd + sha256rnds2" = 13
sha256rnds2 xmm1, xmm2
pshufd xmm0, xmm0, 0x0e
sha256rnds2 xmm2, xmm1

;; x87_fld_fmul_fstp | double through the x87 stack
fld qword [rdi]
fmul qword [rsi]
fstp qword [rdi]
;; x87_fadd_st | register-stack arithmetic
fadd st0, st1
;; x87_fxch | stack exchange
fxch st1
;; x87_fistp | float to int under the x87 rounding mode
fistp qword [rdi]
;; x87_fsin | transcendental
fsin
;; x87_fcomip | compare into EFLAGS
fcomip st0, st1

;; jmp_table | switch dispatch through a table
jmp [rdi + rax*8]
;; call_indirect | indirect call
call rax
;; cpuid | leaves translated code
cpuid
;; rdtsc | time stamp
rdtsc
;; xgetbv | FEX MultiInst "xgetbv constant" = 3
xor ecx, ecx
xgetbv
