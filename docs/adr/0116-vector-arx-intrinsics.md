# ADR 0116 — SSE2 and AVX2 ARX quarter-rounds

Status: accepted (Cairn ADR 0149). See ADR 0115 for its history.

## Evidence

Cairn verifies every 4 KiB block it reads with BLAKE2b-256. Cairn ADR 0149
measured the scalar code at about 71 MB/s against about 800 MB/s for a SIMD
`b2sum`. Tarn has no vector types and Cranelift offers no inline assembly.

## Decision

`arch_x86_64` gains:

- `u64x2_arx4(state *mut u64, x *u64, y *u64, rotations u32)`, SSE2;
- `u64x4_arx4(...)`, the same with AVX2;
- `has_avx2() bool`, which also checks that the system saves the wide registers.

One call runs four add-rotate-xor quarter-rounds, the unit BLAKE2b repeats. The
rotation counts are an argument, so the operation is not tied to one hash. A
whole quarter-round per call matters: values cannot stay in vector registers
between calls, so finer operations would spend their time on loads and stores.

The machine code is in `compiler/backend/src/arx.rs`, emitted like the other
stubs of ADR 0101. It uses only registers a callee may clobber. The AVX2 version
ends with `vzeroupper`.

The lost version also had single operations (`u64x2_add`, `u64x4_rotr`, ...).
No program uses them, so they are not restored.

## Verification

The hosted CPU test compares both versions with scalar code over 500 states and
rotation counts, including 0. The disassembly test compares the bytes with the
documented assembly where `objdump` is LLVM's.
