# ADR 0115 — Atomic u64 words without the hosted runtime

Status: accepted (Cairn SMP and block verification).

This ADR and ADR 0116 were first accepted on 2026-12-02 in commits that were
never pushed and were lost. Both were written again on 2026-12-24 from the
interface that Cairn uses (its ADR 0149 and `services/files/verify_pool.tarn`).

## Evidence

`sync` atomics live in the hosted runtime, so `*-none` programs cannot use
them. Cairn's file service shares a job state between worker threads and needs
an increment that is not lost. `read_volatile`/`write_volatile` give no
read-modify-write operation, and their x86 stores drop the hardware fence.

## Decision

`ffi` gains three unsafe functions over raw pointers:

- `atomic_load_u64(pointer *u64) u64`
- `atomic_store_u64(pointer *mut u64, value u64)`
- `atomic_compare_exchange_u64(pointer *mut u64, expected u64, desired u64) u64`,
  which returns the previous value.

They lower to CLIF `atomic_load`, `atomic_store` and `atomic_cas`: sequentially
consistent, on x86_64 and aarch64, with no runtime symbol. They are not tagged
as volatile stores, so ADR 0104 never removes their fence. The caller provides a
valid pointer aligned to 8 bytes and makes every concurrent access atomic.

Only u64 is offered. Other widths and read-modify-write operations can be
written with compare-exchange, and wait for a program that needs them.

## Verification

`tests/native/pass/ffi_atomic.tarn` covers both outcomes of the exchange.
Concurrent use is exercised by Cairn, not by this suite.
