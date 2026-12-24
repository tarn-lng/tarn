use super::*;

/// Native adapters own no environment. Their signatures reuse the exact C ABI
/// classifier used by external calls; Tarn bodies keep their private ABI.
pub(super) fn emit_callbacks(module: &mut ObjectModule, p: &post::Program, t: &tarn_types::Typed,
    ids: &HashMap<FunctionId, FuncId>) -> Result<HashMap<FunctionId, FuncId>> {
    let symbols = tarn_types::statics::function_targets(&t.decls);
    let mut targets: Vec<_> = p.functions.iter().filter(|f| f.decl.symbol.is_some_and(|s| symbols.binary_search_by_key(&s.0, |s| s.0).is_ok())).map(|f| f.decl.id).collect();
    // Interrupt handlers always need a C-ABI adapter: their trampoline calls it.
    for f in &p.functions {
        if fn_attrs(t, f).is_some_and(|a| a.interrupt || a.pvh_entry || a.arm64_entry) { targets.push(f.decl.id); }
    }
    for f in &p.functions { for b in &f.blocks {
        if let Terminator::Call { callee: Callee::Intrinsic(name), args, .. } = &b.term
            && name == "ffi.callback"
        {
            let [Operand::Const(Const::Fn(id, ts))] = args.as_slice() else { return Err(Error::bug("C callback target missing")); };
            if !ts.is_empty() { return Err(Error::bug("unspecialized C callback")); }
            targets.push(*id);
        }
    }}
    targets.sort_by_key(|id| id.0);
    targets.dedup();
    // The vector table stands in for its (empty) function and needs no adapter.
    targets.retain(|id| !p.functions.get(id.0 as usize).and_then(|f| fn_attrs(t, f)).is_some_and(|a| a.vector_table));
    let mut adapters = HashMap::new();
    for target in targets {
        let f = &p.functions.get(target.0 as usize).ok_or_else(|| Error::bug("C callback target missing"))?.decl;
        if f.kind != FnKind::Body || f.asynchronous.is_some() { return Err(Error::bug("invalid C callback target")); }
        let sig = c_signature(module, f)?;
        let id = module.declare_function(&format!("tarn_c_callback_{}", target.0), Linkage::Local, &sig)
            .map_err(|e| Error::bug(e.to_string()))?;
        let mut ctx = module.make_context();
        ctx.func.signature = sig;
        let mut fb = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fb);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let params = b.block_params(entry).to_vec();
            let callee = module.declare_func_in_func(ids[&target], b.func);
            let call = b.ins().call(callee, &params);
            let results = b.inst_results(call).to_vec();
            b.ins().return_(&results);
            b.seal_all_blocks();
            b.finalize();
        }
        cranelift_codegen::verify_function(&ctx.func, module.isa()).map_err(|e| Error::bug(e.to_string()))?;
        module.define_function(id, &mut ctx).map_err(|e| Error::bug(e.to_string()))?;
        adapters.insert(target, id);
    }
    Ok(adapters)
}

/// `#[export("name")]` (ADR 0101, P6): a global C-ABI symbol that forwards to
/// the ordinary Tarn body. Returns each adapter's section, if it has one.
/// `contract` holds the signatures of the freestanding contract: a program may
/// define those symbols itself, but only with exactly the signature the
/// generated code calls them with.
pub(super) fn emit_exports(module: &mut ObjectModule, p: &post::Program, t: &tarn_types::Typed, ids: &HashMap<FunctionId, FuncId>,
    target: crate::Target, contract: &HashMap<String, cl::Signature>) -> Result<Vec<(FuncId, String)>> {
    let mut sections = Vec::new();
    let mut seen: HashMap<String, String> = HashMap::new();
    for f in &p.functions {
        let Some(attrs) = f.decl.symbol.and_then(|s| t.decls.fn_attrs.get(&s)) else { continue };
        let Some(name) = &attrs.export else { continue };
        // Interrupt handlers and the vector table export their trampoline (emit_interrupts).
        if attrs.interrupt || attrs.vector_table { continue; }
        if f.decl.kind != FnKind::Body || f.decl.asynchronous.is_some() || !f.decl.generics.is_empty() { return Err(Error::bug("invalid exported function")); }
        if let Some(first) = seen.insert(name.clone(), f.decl.name.clone()) {
            return Err(Error::unsupported(format!("symbol `{name}` is exported by both `{first}` and `{}`", f.decl.name)));
        }
        crate::statics::check_export_name(name, target, true)?;
        let sig = c_signature(module, &f.decl).map_err(|e| Error::unsupported(format!("exported function `{}`: {}", f.decl.name, e.message)))?;
        if let Some(required) = contract.get(name.as_str()).filter(|_| target.os == crate::Os::None) {
            if required.params != sig.params || required.returns != sig.returns {
                let show = |s: &cl::Signature| format!("({}) -> {}", s.params.iter().map(|a| a.value_type.to_string()).collect::<Vec<_>>().join(", "), s.returns.first().map_or("void".to_string(), |a| a.value_type.to_string()));
                return Err(Error::unsupported(format!(
                    "`{name}` is part of the freestanding contract and must have the signature {} (usize and raw pointers are i64); `{}` has {}",
                    show(required), f.decl.name, show(&sig)
                )));
            }
        }
        let id = module.declare_function(name, Linkage::Export, &sig).map_err(|e| Error::unsupported(format!("exported symbol `{name}` conflicts with another declaration: {e}")))?;
        define_adapter(module, id, sig, ids[&f.decl.id])?;
        if let Some(section) = &attrs.section { sections.push((id, section.clone())); }
    }
    Ok(sections)
}

fn fn_attrs<'a>(t: &'a tarn_types::Typed, f: &post::Function) -> Option<&'a tarn_types::statics::FnAttrs> {
    f.decl.symbol.and_then(|s| t.decls.fn_attrs.get(&s))
}

/// `#[interrupt]` trampolines and the `#[vector_table]` (ADR 0101, P7). Each
/// handler gets an entry sequence (see `crate::interrupt`) that calls the C-ABI
/// adapter of its Tarn body; `ffi.callback(handler)` and `#[export]` then name
/// the trampoline, so `c_callbacks` is rewritten to point at it. Returns the
/// sections trampolines were asked to live in.
pub(super) fn emit_interrupts(module: &mut ObjectModule, p: &post::Program, t: &tarn_types::Typed, target: crate::Target,
    c_callbacks: &mut HashMap<FunctionId, FuncId>) -> Result<Vec<(FuncId, String)>> {
    use cranelift_module::{ModuleReloc, ModuleRelocTarget};
    let mut sections = Vec::new();
    let handlers: Vec<&post::Function> = p.functions.iter().filter(|f| fn_attrs(t, f).is_some_and(|a| a.interrupt)).collect();
    let tables: Vec<&post::Function> = p.functions.iter().filter(|f| fn_attrs(t, f).is_some_and(|a| a.vector_table)).collect();
    if handlers.is_empty() && tables.is_empty() { return Ok(sections); }
    if target.os != crate::Os::None {
        return Err(Error::unsupported(format!("`#[interrupt]` and `#[vector_table]` need a freestanding `*-none` target, not {target}")));
    }
    let (call, alignment) = match target.arch {
        crate::Arch::X86_64 => (cranelift_codegen::binemit::Reloc::X86CallPCRel4, 16),
        crate::Arch::Aarch64 => (cranelift_codegen::binemit::Reloc::Arm64Call, 4),
    };
    let mut trampolines: HashMap<FunctionId, FuncId> = HashMap::new();
    let mut slots: Vec<Option<(u32, FuncId, String)>> = vec![None; 16];
    for f in handlers {
        let attrs = fn_attrs(t, f).ok_or_else(|| Error::bug("interrupt attributes"))?;
        let adapter = *c_callbacks.get(&f.decl.id).ok_or_else(|| Error::bug("interrupt adapter missing"))?;
        let sig = module.declarations().get_function_decl(adapter).signature.clone();
        let error_code = match (target.arch, sig.params.len()) {
            (_, 1) => false,
            (crate::Arch::X86_64, 2) => true,
            (crate::Arch::Aarch64, 2) => return Err(Error::unsupported(format!(
                "interrupt handler `{}` takes an error code, which exists only on x86_64; an aarch64 handler is `fn(frame *mut ExceptionFrame)`", f.decl.name))),
            _ => return Err(Error::bug("interrupt handler arity")),
        };
        if attrs.vector.is_some() && target.arch != crate::Arch::Aarch64 {
            return Err(Error::unsupported(format!("`#[interrupt({})]` on `{}`: vector table slots exist only on aarch64; x86_64 handlers are installed in the IDT at run time", attrs.vector.unwrap_or(0), f.decl.name)));
        }
        let name = format!("tarn_interrupt_{}_{}", f.decl.id.0, f.decl.name.split("::").next().unwrap_or("handler"));
        let linkage = match &attrs.export {
            Some(symbol) => {
                crate::statics::check_export_name(symbol, target, true)?;
                Linkage::Export
            }
            None => Linkage::Local,
        };
        let symbol = attrs.export.clone().unwrap_or(name);
        let id = module.declare_function(&symbol, linkage, &sig).map_err(|e| Error::unsupported(format!("exported symbol `{symbol}` conflicts with another declaration: {e}")))?;
        let trampoline = crate::interrupt::trampoline(target.arch, error_code);
        let relocs = [ModuleReloc { offset: trampoline.call_at as u32, kind: call, name: ModuleRelocTarget::from(adapter), addend: if target.arch == crate::Arch::X86_64 { -4 } else { 0 } }];
        module.define_function_bytes(id, alignment, &trampoline.code, &relocs).map_err(|e| Error::bug(e.to_string()))?;
        if let Some(section) = &attrs.section { sections.push((id, section.clone())); }
        if let Some(slot) = attrs.vector {
            if let Some((_, _, first)) = &slots[slot as usize] {
                return Err(Error::unsupported(format!("vector table slot {slot} is used by both `{first}` and `{}`", f.decl.name)));
            }
            slots[slot as usize] = Some((slot, id, f.decl.name.clone()));
        }
        trampolines.insert(f.decl.id, id);
        c_callbacks.insert(f.decl.id, id);
    }
    if tables.len() > 1 { return Err(Error::unsupported("a program has at most one `#[vector_table]` function")); }
    match tables.first() {
        None => {
            if let Some((slot, _, name)) = slots.iter().flatten().next() {
                return Err(Error::unsupported(format!("`#[interrupt({slot})]` on `{name}` needs a `#[vector_table]` function to hold the slot")));
            }
        }
        Some(f) => {
            if target.arch != crate::Arch::Aarch64 {
                return Err(Error::unsupported("`#[vector_table]` builds an aarch64 exception vector table; x86_64 uses an IDT filled at run time"));
            }
            let attrs = fn_attrs(t, f).ok_or_else(|| Error::bug("vector table attributes"))?;
            let mut bytes = Vec::with_capacity(2048);
            let mut relocs = Vec::new();
            for slot in 0..16u32 {
                bytes.extend(crate::interrupt::BRANCH.to_le_bytes());
                bytes.resize(((slot + 1) * 128) as usize, 0);
                // Unfilled slots keep `b .`; filled ones branch to their trampoline.
                if let Some((_, id, _)) = &slots[slot as usize] {
                    relocs.push(ModuleReloc { offset: slot * 128, kind: call, name: ModuleRelocTarget::from(*id), addend: 0 });
                }
            }
            let linkage = if attrs.export.is_some() { Linkage::Export } else { Linkage::Local };
            let symbol = match &attrs.export {
                Some(symbol) => {
                    crate::statics::check_export_name(symbol, target, true)?;
                    symbol.as_str()
                }
                None => "tarn_vector_table",
            };
            let mut sig = module.make_signature();
            sig.call_conv = module.isa().default_call_conv();
            let id = module.declare_function(symbol, linkage, &sig).map_err(|e| Error::unsupported(format!("exported symbol `{symbol}` conflicts with another declaration: {e}")))?;
            module.define_function_bytes(id, 2048, &bytes, &relocs).map_err(|e| Error::bug(e.to_string()))?;
            if let Some(section) = &attrs.section { sections.push((id, section.clone())); }
            c_callbacks.insert(f.decl.id, id);
        }
    }
    Ok(sections)
}

/// `#[pvh_entry]` (ADR 0101, P8): the 32-bit boot stub, its page tables and
/// the ELF note that tells a PVH loader where it is (see `crate::pvh`).
pub(super) fn emit_pvh(module: &mut ObjectModule, p: &post::Program, t: &tarn_types::Typed, target: crate::Target,
    c_callbacks: &HashMap<FunctionId, FuncId>) -> Result<Option<FuncId>> {
    let entries: Vec<&post::Function> = p.functions.iter().filter(|f| fn_attrs(t, f).is_some_and(|a| a.pvh_entry)).collect();
    let Some(first) = entries.first() else { return Ok(None) };
    if target.os != crate::Os::None || target.arch != crate::Arch::X86_64 {
        return Err(Error::unsupported(format!("`#[pvh_entry]` builds x86_64 PVH boot code and needs the `x86_64-none` target, not {target}")));
    }
    if entries.len() > 1 {
        return Err(Error::unsupported(format!("a program has at most one `#[pvh_entry]` function; found `{}` and `{}`", first.decl.name, entries[1].decl.name)));
    }
    let adapter = *c_callbacks.get(&first.decl.id).ok_or_else(|| Error::bug("PVH entry adapter missing"))?;
    crate::pvh::emit(module, adapter, fn_attrs(t, first).unwrap().pvh).map(Some)
}

/// A function with `sig` that forwards its arguments to `target`.
fn define_adapter(module: &mut ObjectModule, id: FuncId, sig: cl::Signature, target: FuncId) -> Result<()> {
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let mut fb = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fb);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let params = b.block_params(entry).to_vec();
        let callee = module.declare_func_in_func(target, b.func);
        let call = b.ins().call(callee, &params);
        let results = b.inst_results(call).to_vec();
        b.ins().return_(&results);
        b.seal_all_blocks();
        b.finalize();
    }
    cranelift_codegen::verify_function(&ctx.func, module.isa()).map_err(|e| Error::bug(e.to_string()))?;
    module.define_function(id, &mut ctx).map_err(|e| Error::bug(e.to_string()))?;
    Ok(())
}

impl Cx<'_, '_> {
    /// Trusted `ffi` intrinsics (ADRs 0047/0080). Pointer conversions do not
    /// access pointee storage; scalar reads/writes are explicitly unsafe APIs.
    pub(super) fn ffi(&mut self, name: &str, args: &[Val], dest: &Ty) -> Result<Option<Val>> {
        let Some(operation) = name.strip_prefix("ffi.") else { return Ok(None) };
        let word = |v: &Val| v.value.ok_or_else(|| Error::bug("ffi operand"));
        // `of(&data)` with an inferred unsized T would yield the address of a
        // temporary (pointer, length) pair, not of the data.
        if let ("of" | "of_mut", [a]) = (operation, args)
            && matches!(&a.ty, Ty::Ref(_, inner) if matches!(inner.as_ref(), Ty::Slice(_) | Ty::Any(_)))
        {
            return Err(Error::unsupported("ffi.of on a slice or dynamic reference; use ffi.slice"));
        }
        // Compiler-generated address projections use the same unrestricted
        // C layout as static emission, including large fixed arrays.
        if let Some(field) = operation.strip_prefix("project_field.") {
            let index: usize = field.parse().map_err(|_| Error::bug("raw field index"))?;
            let [pointer] = args else { return Err(Error::bug("raw field operands")) };
            let Ty::Ptr(mutable, inner) = &pointer.ty else { return Err(Error::bug("raw field pointer")) };
            let layout = tarn_ir::layout::static_layout(self.t, inner).map_err(|e| Error::unsupported(e.message))?;
            let (offset, field_ty) = layout.fields.get(index).ok_or_else(|| Error::bug("raw field layout"))?;
            if *dest != Ty::Ptr(*mutable, Box::new(field_ty.clone())) { return Err(Error::bug("raw field result")); }
            let value = self.b.ins().iadd_imm(word(pointer)?, i64::from(*offset));
            return Ok(Some(Val { value: Some(value), ty: dest.clone() }));
        }
        let value = match (operation, args, dest) {
            ("project_index", [pointer, index], Ty::Ptr(mutable, element)) => {
                let Ty::Ptr(source_mutable, inner) = &pointer.ty else { return Err(Error::bug("raw index pointer")) };
                let Ty::Array(source_element, len) = inner.as_ref() else { return Err(Error::bug("raw index array")) };
                if mutable != source_mutable || element != source_element || index.ty != Ty::Int(IntTy::Usize) { return Err(Error::bug("raw index result")); }
                let index = word(index)?;
                let bad = self.b.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, index, *len as i64);
                self.fault_if(bad);
                let stride = tarn_ir::layout::static_layout(self.t, element).map_err(|e| Error::unsupported(e.message))?.size;
                let bytes = self.b.ins().imul_imm(index, i64::from(stride));
                self.b.ins().iadd(word(pointer)?, bytes)
            }
            ("_read", [pointer], ty) => {
                if c_type(ty).is_none() { return Err(Error::unsupported("ffi.read supports only scalars and raw pointers")); }
                if !matches!(&pointer.ty, Ty::Ptr(false, inner) if inner.as_ref() == ty) { return Err(Error::bug("ffi.read pointer type")); }
                self.b.ins().load(scalar(ty).unwrap(), cl::MemFlags::new(), word(pointer)?, 0)
            }
            ("_write", [pointer, value], Ty::Void) => {
                if c_type(&value.ty).is_none() { return Err(Error::unsupported("ffi.write supports only scalars and raw pointers")); }
                if !matches!(&pointer.ty, Ty::Ptr(true, inner) if inner.as_ref() == &value.ty) { return Err(Error::bug("ffi.write pointer type")); }
                self.b.ins().store(cl::MemFlags::new(), word(value)?, word(pointer)?, 0);
                return Ok(Some(Val { value: None, ty: Ty::Void }));
            }
            // Volatile twins (ADR 0101, P4). Cranelift's alias analysis forwards
            // stores to loads and merges repeated loads of one address for
            // plain memory operations, so volatile accesses are emitted as
            // atomic ones: those are memory fences for that analysis and are
            // never forwarded, merged, reordered or dropped. ADR 0104 relaxes
            // the tagged x86 store's hardware fence after optimization; ARM
            // keeps the stronger SeqCst lowering. Only 8..64-bit integers and
            // pointers have atomic forms; floats go through an integer bitcast.
            ("_read_volatile", [pointer], ty) => {
                if c_type(ty).is_none() { return Err(Error::unsupported("ffi.read_volatile supports only scalars and raw pointers")); }
                if !matches!(&pointer.ty, Ty::Ptr(false, inner) if inner.as_ref() == ty) { return Err(Error::bug("ffi.read_volatile pointer type")); }
                let (clt, bits) = Self::volatile_type(ty)?;
                let v = self.b.ins().atomic_load(clt, cl::MemFlags::new(), word(pointer)?);
                self.volatile_finish(v, bits, ty)
            }
            ("_write_volatile", [pointer, value], Ty::Void) => {
                if c_type(&value.ty).is_none() { return Err(Error::unsupported("ffi.write_volatile supports only scalars and raw pointers")); }
                if !matches!(&pointer.ty, Ty::Ptr(true, inner) if inner.as_ref() == &value.ty) { return Err(Error::bug("ffi.write_volatile pointer type")); }
                let (clt, _) = Self::volatile_type(&value.ty)?;
                let raw = word(value)?;
                let raw = if self.b.func.dfg.value_type(raw) == clt { raw } else { self.b.ins().bitcast(clt, cl::MemFlags::new(), raw) };
                let store = self.b.ins().atomic_store(cl::MemFlags::new(), raw, word(pointer)?);
                if self.runtime.target.is_some_and(|t| t.arch == crate::Arch::X86_64) {
                    // Preserve the optimizer's atomic side effects, then relax
                    // only this volatile store's hardware fence (ADR 0104).
                    self.b.func.set_srcloc(store, cl::SourceLoc::new(crate::arch::VOLATILE_STORE_LOC | store.as_u32()));
                }
                return Ok(Some(Val { value: None, ty: Ty::Void }));
            }
            // Aligned u64 words shared between CPUs (ADR 0115). CLIF atomics are
            // sequentially consistent and need no runtime. Unlike a volatile
            // store, this store keeps its hardware fence.
            ("_atomic_load_u64", [pointer], Ty::Int(IntTy::U64)) if pointer.ty == Ty::Ptr(false, Box::new(Ty::Int(IntTy::U64))) =>
                self.b.ins().atomic_load(types::I64, cl::MemFlags::new(), word(pointer)?),
            ("_atomic_store_u64", [pointer, value], Ty::Void)
                if pointer.ty == Ty::Ptr(true, Box::new(Ty::Int(IntTy::U64))) && value.ty == Ty::Int(IntTy::U64) =>
            {
                self.b.ins().atomic_store(cl::MemFlags::new(), word(value)?, word(pointer)?);
                return Ok(Some(Val { value: None, ty: Ty::Void }));
            }
            ("_atomic_compare_exchange_u64", [pointer, expected, desired], Ty::Int(IntTy::U64))
                if pointer.ty == Ty::Ptr(true, Box::new(Ty::Int(IntTy::U64))) && expected.ty == *dest && desired.ty == *dest =>
                self.b.ins().atomic_cas(cl::MemFlags::new(), word(pointer)?, word(expected)?, word(desired)?),
            ("fence", [], Ty::Void) => {
                self.b.ins().fence();
                return Ok(Some(Val { value: None, ty: Ty::Void }));
            }
            ("null", [], Ty::Ptr(true, _)) => self.b.ins().iconst(types::I64, 0),
            ("of", [a], Ty::Ptr(false, _)) if matches!(a.ty, Ty::Ref(false, _)) => word(a)?,
            ("of_mut", [a], Ty::Ptr(true, _)) if matches!(a.ty, Ty::Ref(true, _)) => word(a)?,
            ("slice", [a], Ty::Ptr(false, _)) | ("slice_mut", [a], Ty::Ptr(true, _))
                if matches!(&a.ty, Ty::Ref(_, s) if matches!(s.as_ref(), Ty::Slice(_))) =>
            {
                let fat = word(a)?;
                self.b.ins().load(types::I64, cl::MemFlags::new(), fat, 0)
            }
            ("to_const", [a], Ty::Ptr(false, _)) if matches!(a.ty, Ty::Ptr(true, _)) => word(a)?,
            ("address", [a], Ty::Int(IntTy::Usize)) if matches!(a.ty, Ty::Ptr(..)) => word(a)?,
            ("from_address", [a], Ty::Ptr(true, _)) if a.ty == Ty::Int(IntTy::Usize) => word(a)?,
            // Address arithmetic only (wrapping, like `address` + `from_address`);
            // the stride is the pointee's size.
            ("offset", [p, count], Ty::Ptr(false, inner)) | ("offset_mut", [p, count], Ty::Ptr(true, inner))
                if p.ty == *dest && count.ty == Ty::Int(IntTy::Usize) =>
            {
                let stride = i64::from(layout::layout(self.t, inner)?.size);
                let bytes = self.b.ins().imul_imm(word(count)?, stride);
                self.b.ins().iadd(word(p)?, bytes)
            }
            _ => return Err(Error::bug(format!("ffi intrinsic {name} shape"))),
        };
        Ok(Some(Val { value: Some(value), ty: dest.clone() }))
    }

    fn volatile_type(ty: &Ty) -> Result<(cl::Type, u32)> {
        let t = scalar(ty).ok_or_else(|| Error::unsupported("volatile access to this type"))?;
        let int = match t { types::F32 => types::I32, types::F64 => types::I64, other => other };
        Ok((int, int.bits()))
    }

    fn volatile_finish(&mut self, v: cl::Value, _bits: u32, ty: &Ty) -> cl::Value {
        let want = scalar(ty).unwrap();
        if want == self.b.func.dfg.value_type(v) { v } else { self.b.ins().bitcast(want, cl::MemFlags::new(), v) }
    }

    /// Native CLIF where possible; otherwise ABI calls whose short sequences
    /// are substituted after codegen (ADRs 0101, 0104; see `crate::arch`).
    pub(super) fn arch(&mut self, name: &str, args: &[Val], dest: &Ty) -> Result<Option<Val>> {
        let Some((module_name, _)) = name.split_once('.') else { return Ok(None) };
        if crate::arch::module_arch(module_name).is_none() { return Ok(None); }
        let target = self.runtime.target.ok_or_else(|| Error::bug("no target"))?;
        let (id, stub) = self.runtime.stubs.id(self.module, target, name)?;
        if args.len() != stub.params.len() { return Err(Error::bug(format!("{name} arity"))); }
        let values: Vec<cl::Value> = args.iter().map(|a| a.value.ok_or_else(|| Error::bug("CPU intrinsic operand"))).collect::<Result<_>>()?;
        for (value, ty) in values.iter().zip(&stub.params) {
            if self.b.func.dfg.value_type(*value) != *ty { return Err(Error::bug(format!("{name} operand type"))); }
        }
        if target.arch == crate::Arch::X86_64 && matches!(name, "arch_x86_64._int3" | "arch_x86_64.int3") {
            self.b.ins().debugtrap();
            return Ok(Some(Val { value: None, ty: dest.clone() }));
        }
        let callee = self.module.declare_func_in_func(id, self.b.func);
        let call = self.b.ins().call(callee, &values);
        let value = self.b.inst_results(call).first().copied();
        Ok(Some(Val { value, ty: dest.clone() }))
    }
}

/// arm64 Linux Image entry (ADR 0106).
pub(super) fn emit_arm64(module: &mut ObjectModule, p: &post::Program, t: &tarn_types::Typed, target: crate::Target,
    callbacks: &HashMap<FunctionId, FuncId>) -> Result<Option<FuncId>> {
    let entries: Vec<_> = p.functions.iter().filter(|f| fn_attrs(t, f).is_some_and(|a| a.arm64_entry)).collect();
    let Some(first) = entries.first() else { return Ok(None) };
    if target.os != crate::Os::None || target.arch != crate::Arch::Aarch64 {
        return Err(Error::unsupported("`#[arm64_entry]` requires aarch64-none"));
    }
    if entries.len() != 1 { return Err(Error::unsupported("at most one `#[arm64_entry]` is allowed")); }
    crate::arm64::emit(module, *callbacks.get(&first.decl.id).ok_or_else(|| Error::bug("arm64 adapter missing"))?).map(Some)
}
