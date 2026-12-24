# C interop (FFI)

Design: [ADR 0047](adr/0047-native-c-ffi.md) and
[ADR 0080](adr/0080-static-c-callbacks.md). Linux x86_64 (System V) and
ARM64 (AAPCS64).

## Calling C

```tarn
import "ffi"
extern "C" fn strlen(text *u8) usize

fn main() {
    match ffi.CString.new(&"héllo") {
        Some(text) => { unsafe { print(strlen(text.as_ptr())) } }   // 6
        None => {}
    }
}
```

Every `extern "C"` call requires `unsafe`. Native builds accept `bool`,
fixed-width integers, `usize`/`isize`, `f32`/`f64`, raw pointers and `void`
results. Other types (references, strings, structs, slices) remain valid in
declarations for contract checking (ADR 0031) but fail native builds. Symbols
resolve against libc and libm unless another library is granted at build time.

Tarn does not parse C source or verify a C implementation. Declarations are
the binding author's ABI promises. C `int`/GLib `gboolean` use `i32`;
C `_Bool` uses `bool`. An incorrect declaration is unsafe.

Foreign and `unsafe fn` functions cannot become ordinary `fn` values (E3082):
that would erase their unsafe call requirement. Call them directly inside
`unsafe` or write a Tarn wrapper that checks their preconditions.

## Raw pointers

`*T` and `*mut T` are Copy machine addresses. They carry no loan and have
neither Transfer nor Share, so they cannot cross a native task boundary
(E3047), even inside a Copy struct. `*[]T` and `*any I` are rejected (E3072).

Creating, converting, moving and comparing pointers is safe because nothing
is accessed. `*mut T` coerces to `*T` implicitly, and `==`/`!=` compare two
pointers of the same type by address (ADR 0088):

| `ffi` | |
|---|---|
| `null<T>() *mut T` | null pointer; type from context |
| `of(&T) *T`, `of_mut(&mut T) *mut T` | address of a borrowed value; the borrow ends at the call |
| `slice(&[]T) *T`, `slice_mut(&mut []T) *mut T` | address of the first element |
| `vec(&Vec<T>) *T`, `vec_mut(&mut Vec<T>) *mut T` | address of a vector's first element |
| `offset(*T, usize) *T`, `offset_mut(*mut T, usize) *mut T` | moved by `n` elements of `T` (wrapping address arithmetic) |
| `to_const(*mut T) *T` | explicit form of the implicit `*mut T → *T` coercion |
| `address(*T) usize`, `from_address<T>(usize) *mut T`, `is_null(*T)` | numeric view, e.g. `(void*)-1` sentinels |

Because a pointer does not keep its pointee borrowed, the caller must keep the
pointee alive and unmoved for as long as C may use it. Reading memory through
a pointer is an `unsafe fn`:

| `ffi` unsafe | requires |
|---|---|
| `copy_bytes(*u8, count) Vec<u8>` | valid for reading `count` bytes |
| `string_from_c(*u8) Option<string>` | non-null, NUL-terminated; None if not UTF-8 |
| `read<T: Copy>(*T) T` | one initialized scalar/raw pointer at a valid, aligned address |
| `write<T: Copy>(*mut T, T)` | valid, aligned writable scalar/raw-pointer storage |
| `read_volatile<T: Copy>(*T) T`, `write_volatile<T: Copy>(*mut T, T)` | same as `read`/`write`; the access always happens (see below) |
| `atomic_load_u64(*u64) u64`, `atomic_store_u64(*mut u64, u64)`, `atomic_compare_exchange_u64(*mut u64, expected, desired) u64` | valid u64 aligned to 8 bytes; every concurrent access is atomic (ADR 0115) |

`read`/`write` require appropriate access, respect for active loans, and
synchronization against concurrent access. A bool read requires a 0 or 1 byte.
They do not expose aggregate layout or convert raw pointers into Tarn
references. Unsupported types fail native builds.

### Volatile access and fences (ADR 0101)

For memory-mapped device registers: `ffi.read_volatile(p)` and
`ffi.write_volatile(p, v)` make the compiler emit exactly one access each, in
program order relative to every other volatile access and `ffi.fence()`. They are never
merged, forwarded from an earlier store, hoisted or deleted, even when the
value is unused. Calling them outside `unsafe` is error E3071. `ffi.fence()`
(safe) is a full memory fence for compiler and CPU (`mfence` / `dmb ish`) and
needs no runtime, so it works on `*-none` targets. Port I/O, control
registers and other CPU instructions are in docs/arch.md.

On x86_64, volatile scalar loads and stores use plain `mov` (plus inert NOP
padding), without an implicit `mfence` after each store (ADR 0104). They keep
compiler ordering and are not atomics for synchronization. The kernel must
map MMIO with the device's required memory type, normally uncached (UC);
volatile access does not configure PAT/MTRRs or flush write-combining buffers.
Use `ffi.fence()` where a device protocol or ordering with normal memory needs
a full fence. aarch64 retains the stronger `ldar`/`stlr` lowering; explicit
fences remain `dmb ish`.

```
import "ffi"
fn main() {
    uart: *mut u32 := ffi.from_address(0x10000000)
    unsafe {
        ffi.write_volatile(uart, 65)
        ffi.write_volatile(uart, 65)   // both writes are emitted
        ffi.fence()
        status := ffi.read_volatile(ffi.to_const(uart))
    }
}
```

Volatile accesses are lowered to sequentially consistent atomic loads and
stores (the only Cranelift memory operations its optimizer never merges or
forwards), so they cost a fence after each store on x86_64 (`mfence`) and use
`ldar`/`stlr` on aarch64. The address must be naturally aligned; `bool`,
integers, floats and raw pointers are supported, aggregates are not.

`CString.new(&string) Option<CString>` makes an owned NUL-terminated copy
(None for interior NUL); `as_ptr()` is valid while the CString is alive and
unmoved.

## unsafe fn

`unsafe fn` declares a function whose callers must write `unsafe { ... }`
(E3071), after checking its documented requirements. Its own body is not
implicitly unsafe: unsafe operations inside still need a block.

## Callbacks from C into Tarn

`ffi.callback(handler)` returns an erased `*u8` address of a static C ABI
adapter generated as native code. The handler must directly name an ordinary,
non-generic Tarn function. Qualified names such as `handlers.clicked` work.
Closures, callable locals, async, unsafe and foreign handlers are rejected
(E3081). Arguments/results use the scalar C ABI above; a void result works.

`ffi.callback(handler)` also works in static initializers, including arrays
and struct fields ([ADR 0102](adr/0102-static-function-addresses.md)):

```tarn
import "ffi"
fn first() {}
fn second() {}
static HANDLERS [3]*u8 = [3]*u8{ffi.callback(first), ffi.callback(second), ffi.null()}
```

These are linker relocations to the same adapters as runtime callbacks;
otherwise unused functions are retained. Static callbacks reject nonconstant
targets and unsupported signatures with E3085. An exported function still
uses its C adapter; a freestanding interrupt handler uses its trampoline.
Calling an erased pointer from C still requires the exact prototype.

The [complete GLib example](../examples/glib_callback/main.tarn) registers
`ffi.callback(tick)` with an explicit `ffi.of_mut(&mut count)` context. Its
handler reads/writes the count and returns 0 after three dispatches, removing
the source before the context leaves scope:

```sh
tarn run examples/glib_callback/main.tarn --link glib-2.0
# 3
```

Creating the address is safe and allocates no environment. Its code lasts for
the executable's lifetime; it owns no context. Passing it to C is unsafe:
the C prototype must match exactly, and any context must remain alive and
unmoved until the handler is disconnected or the source is removed. The
caller also controls threading and reentrancy. A raw pointer does not retain
a loan. Panics inside handlers abort the process; there is no unwinding into C.

Variadic C calls, guaranteed C aggregate layout/by-value calls, captured
callback environments and automatic foreign-resource destruction remain
unsupported.

## Fixed-layout data and exported symbols

`#[export("name")]` makes a Tarn function callable from C by name, and
`static` items give C-layout global data an address (`ffi.address(NAME)`).
Both, with `#[section]` and linking a kernel, are described in
[docs/freestanding.md](freestanding.md). `#[interrupt]` functions, entered
by hardware rather than by a C call, are covered there too; `ffi.callback` of
one returns its trampoline.

## Linking libraries

```
tarn build app.tarn --link sqlite3
tarn run app.tarn --link :libsqlite3.so.0   # exact file when no dev symlink exists
```

A package declares its libraries once in `tarn.toml`, and `build`, `run`,
`test` and `profile` link them before any `--link` flags (ADR 0091):

```toml
[native]
links = ["gtk-4", "gio-2.0", "gobject-2.0"]
```

Linking is a build-time grant by the package author, never something source
code or an import can request. Only the entry package's manifest grants links;
a dependency's `[native]` table is ignored. Names use the `--link` spelling: a
library name (`-lname`) or `:exact-file`. Option- or path-like values are
rejected. Missing symbols and libraries are reported by name, and well-known
prefixes suggest the library (`g_list_model_*` → `gio-2.0`). Opaque C handles are ordinary empty structs used behind pointers:

```tarn
struct Db {}
extern "C" fn sqlite3_open(path *u8, db *mut *mut Db) i32
```

## Native binaries and the safety boundary

The backend emits machine code in an ELF object. The system C toolchain
compiles the embedded C runtime and links the object with the granted native
libraries into an executable. No C source is generated for callback adapters.
Building currently requires `cc` and runtime headers. Running a dynamically
linked executable requires compatible shared libraries; native does not mean
self-contained or statically linked.

Ownership and borrowing check Tarn code, not arbitrary C. Unsafe FFI and the
native runtime are trusted boundaries. A safe wrapper must uphold the foreign
API's contracts, but cannot prove the library implementation correct. A C bug
can corrupt the same process. Use a separate process and IPC when a native
dependency requires isolation; `unsafe` and `--link` do not provide a sandbox.


## Raw field and array element pointers

Inside `unsafe`, field syntax on a raw pointer computes the field's address;
index syntax on a pointer to a fixed array computes an element's address.
Static names are raw pointers, so they use the same syntax (ADR 0103):

```tarn
import "ffi"

struct Registers {
    status u32
    data [4]u64
}
static mut DEVICE Registers
fn update(index usize, value u64) {
    unsafe { ffi.write_volatile(DEVICE.data[index], value) }
}
```

`*mut Struct` projects to `*mut Field`; `*Struct` projects to `*Field`.
Nested projections never read the enclosing value or create Tarn references.
Fields keep normal visibility and C layout, including padding. Array indices
are `usize` and bounds checked; ranges and pointers to non-arrays cannot be
indexed. Use `ffi.read`/`write` or the volatile variants to access the projected
scalar. Projections cannot be assigned to directly. Validity, alignment,
aliasing, initialized bytes and synchronization remain the unsafe caller's
responsibility; volatile access does not provide atomic synchronization.
