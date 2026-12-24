use std::collections::{HashMap, HashSet};

use cranelift::prelude::*;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, FuncId, Linkage, Module};

use flux_ir::{CompiledProgram, Inst, IrStmt, NodeKind};

use flux_value::TaggedVal;

use super::lower_inst::lower_insts;
use super::lower_stmt::lower_stmts;
use super::numeric::{
    func_is_numeric, is_numeric_code, max_call_argc_in_code, max_call_argc_in_stmts, stmts_numeric,
};
use super::slots::SlotLayout;
use super::tables::JitTables;

/// Imported host helpers used while lowering IR → Cranelift.
pub(crate) struct HostFuncs {
    pub array_push: FuncId,
    pub array_finish: FuncId,
    pub array_len: FuncId,
    pub array_get: FuncId,
    pub range: FuncId,
    pub string_concat: FuncId,
    pub array_index: FuncId,
    pub value_eq: FuncId,
    pub make_enum: FuncId,
    pub enum_variant_eq: FuncId,
    pub enum_payload_get: FuncId,
    pub call_builtin: FuncId,
    pub cast: FuncId,
    pub arith: FuncId,
    pub neg: FuncId,
    pub cmp: FuncId,
}

impl HostFuncs {
    pub(crate) fn declare(module: &mut JITModule) -> Self {
        let mut push_sig = module.make_signature();
        push_sig.params.push(AbiParam::new(types::I64));
        push_sig.params.push(AbiParam::new(types::I64));
        let array_push = module
            .declare_function("flux_jit_array_push", Linkage::Import, &push_sig)
            .expect("declare flux_jit_array_push");

        let mut finish_sig = module.make_signature();
        finish_sig.params.push(AbiParam::new(types::I64));
        finish_sig.returns.push(AbiParam::new(types::I64));
        finish_sig.returns.push(AbiParam::new(types::I64));
        let array_finish = module
            .declare_function("flux_jit_array_finish", Linkage::Import, &finish_sig)
            .expect("declare flux_jit_array_finish");

        let mut len_sig = module.make_signature();
        len_sig.params.push(AbiParam::new(types::I64));
        len_sig.returns.push(AbiParam::new(types::I64));
        let array_len = module
            .declare_function("flux_jit_array_len", Linkage::Import, &len_sig)
            .expect("declare flux_jit_array_len");

        let mut get_sig = module.make_signature();
        get_sig.params.push(AbiParam::new(types::I64));
        get_sig.params.push(AbiParam::new(types::I64));
        get_sig.returns.push(AbiParam::new(types::I64));
        get_sig.returns.push(AbiParam::new(types::I64));
        let array_get = module
            .declare_function("flux_jit_array_get", Linkage::Import, &get_sig)
            .expect("declare flux_jit_array_get");

        let mut range_sig = module.make_signature();
        for _ in 0..4 {
            range_sig.params.push(AbiParam::new(types::I64));
        }
        range_sig.returns.push(AbiParam::new(types::I64));
        range_sig.returns.push(AbiParam::new(types::I64));
        let range = module
            .declare_function("flux_jit_range", Linkage::Import, &range_sig)
            .expect("declare flux_jit_range");

        let mut concat_sig = module.make_signature();
        for _ in 0..4 {
            concat_sig.params.push(AbiParam::new(types::I64));
        }
        concat_sig.returns.push(AbiParam::new(types::I64));
        concat_sig.returns.push(AbiParam::new(types::I64));
        let string_concat = module
            .declare_function("flux_jit_string_concat", Linkage::Import, &concat_sig)
            .expect("declare flux_jit_string_concat");
        let array_index = module
            .declare_function("flux_jit_array_index", Linkage::Import, &concat_sig)
            .expect("declare flux_jit_array_index");

        let mut eq_sig = module.make_signature();
        for _ in 0..4 {
            eq_sig.params.push(AbiParam::new(types::I64));
        }
        eq_sig.returns.push(AbiParam::new(types::I64));
        let value_eq = module
            .declare_function("flux_jit_value_eq", Linkage::Import, &eq_sig)
            .expect("declare flux_jit_value_eq");

        let mut make_enum_sig = module.make_signature();
        for _ in 0..5 {
            make_enum_sig.params.push(AbiParam::new(types::I64));
        }
        make_enum_sig.returns.push(AbiParam::new(types::I64));
        make_enum_sig.returns.push(AbiParam::new(types::I64));
        let make_enum = module
            .declare_function("flux_jit_make_enum", Linkage::Import, &make_enum_sig)
            .expect("declare flux_jit_make_enum");

        let mut variant_eq_sig = module.make_signature();
        variant_eq_sig.params.push(AbiParam::new(types::I64));
        variant_eq_sig.params.push(AbiParam::new(types::I64));
        variant_eq_sig.returns.push(AbiParam::new(types::I64));
        let enum_variant_eq = module
            .declare_function("flux_jit_enum_variant_eq", Linkage::Import, &variant_eq_sig)
            .expect("declare flux_jit_enum_variant_eq");

        let mut payload_sig = module.make_signature();
        payload_sig.params.push(AbiParam::new(types::I64));
        payload_sig.returns.push(AbiParam::new(types::I64));
        payload_sig.returns.push(AbiParam::new(types::I64));
        let enum_payload_get = module
            .declare_function("flux_jit_enum_payload_get", Linkage::Import, &payload_sig)
            .expect("declare flux_jit_enum_payload_get");

        let mut builtin_sig = module.make_signature();
        builtin_sig.params.push(AbiParam::new(types::I64));
        builtin_sig.params.push(AbiParam::new(types::I64));
        builtin_sig.params.push(AbiParam::new(types::I64));
        builtin_sig.params.push(AbiParam::new(types::I64));
        builtin_sig.returns.push(AbiParam::new(types::I64));
        builtin_sig.returns.push(AbiParam::new(types::I64));
        let call_builtin = module
            .declare_function("flux_jit_call_builtin", Linkage::Import, &builtin_sig)
            .expect("declare flux_jit_call_builtin");

        let mut cast_sig = module.make_signature();
        for _ in 0..3 {
            cast_sig.params.push(AbiParam::new(types::I64));
        }
        cast_sig.returns.push(AbiParam::new(types::I64));
        cast_sig.returns.push(AbiParam::new(types::I64));
        let cast = module
            .declare_function("flux_jit_cast", Linkage::Import, &cast_sig)
            .expect("declare flux_jit_cast");

        let mut arith_sig = module.make_signature();
        for _ in 0..5 {
            arith_sig.params.push(AbiParam::new(types::I64));
        }
        arith_sig.returns.push(AbiParam::new(types::I64));
        arith_sig.returns.push(AbiParam::new(types::I64));
        let arith = module
            .declare_function("flux_jit_arith", Linkage::Import, &arith_sig)
            .expect("declare flux_jit_arith");

        let mut neg_sig = module.make_signature();
        neg_sig.params.push(AbiParam::new(types::I64));
        neg_sig.params.push(AbiParam::new(types::I64));
        neg_sig.returns.push(AbiParam::new(types::I64));
        neg_sig.returns.push(AbiParam::new(types::I64));
        let neg = module
            .declare_function("flux_jit_neg", Linkage::Import, &neg_sig)
            .expect("declare flux_jit_neg");

        let mut cmp_sig = module.make_signature();
        for _ in 0..5 {
            cmp_sig.params.push(AbiParam::new(types::I64));
        }
        cmp_sig.returns.push(AbiParam::new(types::I64));
        let cmp = module
            .declare_function("flux_jit_cmp", Linkage::Import, &cmp_sig)
            .expect("declare flux_jit_cmp");

        Self {
            array_push,
            array_finish,
            array_len,
            array_get,
            range,
            string_concat,
            array_index,
            value_eq,
            make_enum,
            enum_variant_eq,
            enum_payload_get,
            call_builtin,
            cast,
            arith,
            neg,
            cmp,
        }
    }
}

/// ABI of every compiled leaf: `fn(slots: *const u64) -> TaggedVal`
type ExprFn = unsafe extern "C" fn(*const u64) -> TaggedVal;

#[derive(Clone)]
pub struct CompiledExpr {
    pub func_id: FuncId,
    /// Raw function pointer, valid for the lifetime of `JitEngine`.
    pub ptr: *const u8,
}

unsafe impl Send for CompiledExpr {}
unsafe impl Sync for CompiledExpr {}

#[derive(Debug, Clone, Default)]
pub struct JitStats {
    pub compiled: usize,
    pub fallback: usize,
    pub reasons: HashMap<String, usize>,
    pub fallback_nodes: Vec<String>,
    /// Functions whose bytecode is compiled ([`crate::native`]), which come
    /// before the ones above.
    pub native: Vec<String>,
    /// How often those went back to the VM.
    pub returns: u64,
}

pub struct JitEngine {
    module: JITModule,
    pub layout: SlotLayout,
    pub exprs: HashMap<String, CompiledExpr>,
    pub stmts: HashMap<String, CompiledExpr>,
    pub vm_fallback: HashSet<String>,
    /// Reactive nodes each node/`watch`/`on` entry reads; see [`Self::reads`].
    entry_reads: HashMap<String, HashSet<String>>,
    /// Reactive nodes any function reads (a call may reach any of them).
    fn_reads: HashSet<String>,
    fallback_reasons: HashMap<String, usize>,
    /// `__on_N` → slot pair index for event param binding.
    pub handler_param_slots: HashMap<String, u32>,
    pub tables: JitTables,
    host_slots: u32,
    /// Extra slot pairs beyond reactive nodes for JIT `Call` args / handler params.
    call_scratch_pairs: u32,
}

impl JitEngine {
    pub fn new(program: &CompiledProgram) -> Self {
        let mut flag_builder = settings::builder();
        flag_builder.set("use_colocated_libcalls", "false").unwrap();
        flag_builder.set("is_pic", "false").unwrap();
        flag_builder.set("opt_level", "speed").unwrap();
        let isa = cranelift_native::builder()
            .unwrap_or_else(|e| panic!("unsupported host: {e}"))
            .finish(settings::Flags::new(flag_builder))
            .unwrap();
        let mut jit_builder = JITBuilder::with_isa(isa, default_libcall_names());
        jit_builder.symbol(
            "flux_jit_array_push",
            crate::host::flux_jit_array_push as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_array_finish",
            crate::host::flux_jit_array_finish as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_array_len",
            crate::host::flux_jit_array_len as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_array_get",
            crate::host::flux_jit_array_get as *const u8,
        );
        jit_builder.symbol("flux_jit_range", crate::host::flux_jit_range as *const u8);
        jit_builder.symbol(
            "flux_jit_string_concat",
            crate::host::flux_jit_string_concat as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_array_index",
            crate::host::flux_jit_array_index as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_value_eq",
            crate::host::flux_jit_value_eq as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_make_enum",
            crate::host::flux_jit_make_enum as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_enum_variant_eq",
            crate::host::flux_jit_enum_variant_eq as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_enum_payload_get",
            crate::host::flux_jit_enum_payload_get as *const u8,
        );
        jit_builder.symbol(
            "flux_jit_call_builtin",
            crate::host::flux_jit_call_builtin as *const u8,
        );
        jit_builder.symbol("flux_jit_cast", crate::host::flux_jit_cast as *const u8);
        jit_builder.symbol("flux_jit_arith", crate::host::flux_jit_arith as *const u8);
        jit_builder.symbol("flux_jit_neg", crate::host::flux_jit_neg as *const u8);
        jit_builder.symbol("flux_jit_cmp", crate::host::flux_jit_cmp as *const u8);
        let module = JITModule::new(jit_builder);

        let tables = JitTables::build(program);

        let mut engine = Self {
            module,
            layout: SlotLayout::new(),
            exprs: HashMap::new(),
            stmts: HashMap::new(),
            vm_fallback: HashSet::new(),
            entry_reads: HashMap::new(),
            fn_reads: HashSet::new(),
            fallback_reasons: HashMap::new(),
            handler_param_slots: HashMap::new(),
            tables,
            host_slots: 0,
            call_scratch_pairs: 0,
        };

        let host_funcs = HostFuncs::declare(&mut engine.module);

        for node in &program.nodes {
            engine.layout.alloc(&node.name);
        }
        let is_node = |name: &String| engine.layout.name_to_idx.contains_key(name);
        let mut fn_reads = HashSet::new();
        for f in &program.functions {
            loads_in_stmts(&f.body, &mut fn_reads);
        }
        fn_reads.retain(is_node);
        let mut entry_reads = HashMap::new();
        for node in &program.nodes {
            let mut set = HashSet::new();
            collect_lazy_if_loads_rec(&node.code, &mut set);
            set.retain(is_node);
            entry_reads.insert(node.name.clone(), set);
        }
        for (i, w) in program.watches.iter().enumerate() {
            let mut set = HashSet::new();
            loads_in_stmts(&w.body, &mut set);
            top_level_targets(&w.body, &mut set);
            set.retain(is_node);
            entry_reads.insert(format!("__watch_{i}"), set);
        }
        for (i, h) in program.on_handlers.iter().enumerate() {
            let mut set = HashSet::new();
            loads_in_stmts(&h.body, &mut set);
            top_level_targets(&h.body, &mut set);
            set.retain(is_node);
            entry_reads.insert(format!("__on_{i}"), set);
        }
        engine.fn_reads = fn_reads;
        engine.entry_reads = entry_reads;

        let host_slots = engine.layout.len() as u32;
        engine.host_slots = host_slots;
        // Scratch pairs for call arguments and handler payloads, sized before
        // compiling: the call-depth counter lives in the pair right after
        // them, and compiled calls address it directly.
        let scratch = program
            .functions
            .iter()
            .map(|f| (f.params.len() as u32).max(max_call_argc_in_stmts(&f.body)))
            .chain(program.nodes.iter().map(|n| max_call_argc_in_code(&n.code)))
            .chain(
                program
                    .watches
                    .iter()
                    .map(|w| max_call_argc_in_stmts(&w.body).max(u32::from(w.prev.is_some()))),
            )
            .chain(
                program
                    .on_handlers
                    .iter()
                    .map(|h| max_call_argc_in_stmts(&h.body).max(h.params.len() as u32)),
            )
            .max()
            .unwrap_or(0);
        engine.tables.depth_pair = host_slots + scratch;
        let mut call_scratch_pairs = 0u32;
        let mut jit_fn_ids: HashMap<String, FuncId> = HashMap::new();
        let mut callable: HashSet<String> = HashSet::new();
        for func in &program.functions {
            call_scratch_pairs = call_scratch_pairs
                .max(func.params.len() as u32)
                .max(max_call_argc_in_stmts(&func.body));
            // A body may call functions compiled before it, and itself.
            callable.insert(func.name.clone());
            // A compiled `emit` only queues the event, and only handlers
            // drain that queue; the VM runs the handler at the `emit`, before
            // the next statement. So a function that emits runs on the VM.
            if stmts_emit(&func.body) {
                engine.note_fallback(&func.name, "emits_events");
                callable.remove(&func.name);
                continue;
            }
            // A native call runs on a copy of the slots, so a write to a
            // source would be lost. Its callers are left out with it.
            if stmts_assign_node(&func.body, &engine.layout.name_to_idx) {
                engine.note_fallback(&func.name, "fn_writes_sources");
                callable.remove(&func.name);
                continue;
            }
            if stmts_assign_place(&func.body) {
                engine.note_fallback(&func.name, "place_assignment");
                callable.remove(&func.name);
                continue;
            }
            if stmts_leave_loop(&func.body) {
                engine.note_fallback(&func.name, "break_continue");
                callable.remove(&func.name);
                continue;
            }
            if !func_is_numeric(&func.body, &callable) {
                engine.note_fallback(&func.name, "non_numeric_fn_body");
                callable.remove(&func.name);
                continue;
            }
            let label = format!("fn_{}", func.name);
            match engine.compile_fn_stmts(
                &label,
                &func.body,
                &engine.layout.name_to_idx.clone(),
                host_slots,
                &func.params,
                Some(&func.name),
                &jit_fn_ids,
                &host_funcs,
            ) {
                Some((expr, fid)) => {
                    jit_fn_ids.insert(func.name.clone(), fid);
                    engine.exprs.insert(func.name.clone(), expr);
                }
                None => {
                    engine.note_fallback(&func.name, "compile_failed");
                    callable.remove(&func.name);
                }
            }
        }

        let jit_fn_names: HashSet<String> = jit_fn_ids.keys().cloned().collect();
        // Only an `rfn` can read reactive nodes, and only an `rfn` can call one.
        let reactive_fns: HashSet<&str> = program
            .functions
            .iter()
            .filter(|f| f.reactive)
            .map(|f| f.name.as_str())
            .collect();
        for node in &program.nodes {
            if node.code.is_empty() {
                continue;
            }
            call_scratch_pairs = call_scratch_pairs.max(max_call_argc_in_code(&node.code));
            // Such a node depends only on the nodes its taken branch read,
            // which the VM records as it runs.
            if has_dynamic_deps(&node.code, &engine.layout.name_to_idx, &reactive_fns) {
                engine.note_fallback(&node.name, "dynamic_dependencies");
                continue;
            }
            let label = format!("expr_{}", node.name);
            if is_numeric_code(&node.code, &jit_fn_names) {
                match engine.compile_expr_code(
                    &label,
                    &node.code,
                    &engine.layout.name_to_idx.clone(),
                    host_slots,
                    &jit_fn_ids,
                    &host_funcs,
                ) {
                    Some((expr, _)) => {
                        engine.exprs.insert(node.name.clone(), expr);
                    }
                    None => engine.note_fallback(&node.name, "compile_failed"),
                }
            } else {
                engine.note_fallback(&node.name, "non_numeric_code");
            }
        }

        // A body that writes a source and reads a derived value must see the
        // value recomputed, which only the VM does; so does a call of any
        // function that may read the graph (tracked, `act fn`, or `snap`).
        let derived_names: HashSet<&str> = program
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Derived)
            .map(|n| n.name.as_str())
            .collect();
        let node_names: HashSet<&str> = program.nodes.iter().map(|n| n.name.as_str()).collect();
        let readers = flux_ir::graph_readers(program, |name| node_names.contains(name));
        let tracked_fns: HashSet<&str> = readers.iter().map(String::as_str).collect();
        let reads_after_write = |body: &[IrStmt]| {
            let mut targets = HashSet::new();
            top_level_targets(body, &mut targets);
            if targets.is_empty() {
                return false;
            }
            let mut loads = HashSet::new();
            loads_in_stmts(body, &mut loads);
            loads
                .iter()
                .any(|name| derived_names.contains(name.as_str()))
                || stmts_call_any(body, &tracked_fns)
        };

        for (i, watch) in program.watches.iter().enumerate() {
            call_scratch_pairs = call_scratch_pairs.max(max_call_argc_in_stmts(&watch.body));
            let key = format!("__watch_{i}");
            // The VM runs handlers at the `emit`, before the next statement;
            // compiled code could only run them after the whole body.
            if stmts_emit(&watch.body) {
                engine.note_fallback(&key, "emits_events");
                continue;
            }
            if stmts_assign_place(&watch.body) {
                engine.note_fallback(&key, "place_assignment");
                continue;
            }
            if !stmts_numeric(&watch.body, &jit_fn_names) {
                engine.note_fallback(&key, "non_numeric_watch");
                continue;
            }
            // As for handlers: only top-level assignments are read back.
            if nested_node_assignment(&watch.body, &engine.layout.name_to_idx, false) {
                engine.note_fallback(&key, "conditional_source_assignment");
                continue;
            }
            if reads_after_write(&watch.body) {
                engine.note_fallback(&key, "reads_derived_after_write");
                continue;
            }
            let label = format!("stmt___watch_{i}");
            // `prev` arrives like a handler's parameter.
            let params: Vec<String> = watch.prev.iter().cloned().collect();
            if !params.is_empty() {
                engine.handler_param_slots.insert(key.clone(), host_slots);
                call_scratch_pairs = call_scratch_pairs.max(1);
            }
            if let Some((expr, _)) = engine.compile_fn_stmts(
                &label,
                &watch.body,
                &engine.layout.name_to_idx.clone(),
                host_slots,
                &params,
                None,
                &jit_fn_ids,
                &host_funcs,
            ) {
                engine.stmts.insert(key, expr);
            }
        }
        for (i, handler) in program.on_handlers.iter().enumerate() {
            call_scratch_pairs = call_scratch_pairs.max(max_call_argc_in_stmts(&handler.body));
            let key = format!("__on_{i}");
            if stmts_emit(&handler.body) {
                engine.note_fallback(&key, "emits_events");
                continue;
            }
            if stmts_assign_place(&handler.body) {
                engine.note_fallback(&key, "place_assignment");
                continue;
            }
            if !stmts_numeric(&handler.body, &jit_fn_names) {
                engine.note_fallback(&key, "non_numeric_handler");
                continue;
            }
            // The runtime reads back only top-level assignments, and an
            // assignment runs `watch`es even when it stores the same value,
            // so a conditional one must run where its execution is visible.
            if nested_node_assignment(&handler.body, &engine.layout.name_to_idx, false) {
                engine.note_fallback(&key, "conditional_source_assignment");
                continue;
            }
            if reads_after_write(&handler.body) {
                engine.note_fallback(&key, "reads_derived_after_write");
                continue;
            }
            let label = format!("stmt___on_{i}");
            // The values arrive in the first scratch slots and are copied
            // into locals on entry, so calls may reuse the slots.
            let params = handler.params.clone();
            if !params.is_empty() {
                engine.handler_param_slots.insert(key.clone(), host_slots);
                call_scratch_pairs = call_scratch_pairs.max(params.len() as u32);
            }
            if let Some((expr, _)) = engine.compile_fn_stmts(
                &label,
                &handler.body,
                &engine.layout.name_to_idx.clone(),
                host_slots,
                &params,
                None,
                &jit_fn_ids,
                &host_funcs,
            ) {
                engine.stmts.insert(key, expr);
            }
        }

        debug_assert!(
            call_scratch_pairs <= scratch,
            "scratch pairs sized up front"
        );
        engine.call_scratch_pairs = scratch;
        engine.module.finalize_definitions().unwrap();

        let ids: Vec<(String, FuncId)> = engine
            .exprs
            .iter()
            .chain(engine.stmts.iter())
            .map(|(n, e)| (n.clone(), e.func_id))
            .collect();
        for (name, fid) in ids {
            let ptr = engine.module.get_finalized_function(fid);
            if let Some(e) = engine.exprs.get_mut(&name) {
                e.ptr = ptr;
            } else if let Some(e) = engine.stmts.get_mut(&name) {
                e.ptr = ptr;
            }
        }

        engine
    }

    pub fn stats(&self) -> JitStats {
        JitStats {
            compiled: self.exprs.len() + self.stmts.len(),
            fallback: self.vm_fallback.len(),
            reasons: self.fallback_reasons.clone(),
            fallback_nodes: self.vm_fallback.iter().cloned().collect(),
            native: Vec::new(),
            returns: 0,
        }
    }

    /// Reactive node slots (callee args start at this pair index).
    pub fn host_slot_count(&self) -> u32 {
        self.host_slots
    }

    /// Total slot pairs (`[tag, data]`) required for a JIT call buffer:
    /// nodes, call scratch, and the call-depth counter.
    pub fn slot_capacity_pairs(&self) -> u32 {
        self.host_slots + self.call_scratch_pairs + 1
    }

    /// Reactive nodes the compiled entry `key` (a node, function, `__watch_i`,
    /// or `__on_i`) may read, including through calls, and the ones a handler
    /// assigns (read back after the run). The runtime fills only these slots,
    /// after checking that their values have a tagged form.
    pub fn reads<'a>(&'a self, key: &str) -> impl Iterator<Item = &'a String> + 'a {
        self.entry_reads
            .get(key)
            .into_iter()
            .flatten()
            .chain(self.fn_reads.iter())
    }

    /// Pair whose data word counts active calls (see `flux_value::MAX_CALL_DEPTH`).
    pub fn depth_pair(&self) -> u32 {
        self.tables.depth_pair
    }

    pub fn eval_expr_with(&self, name: &str, slots: &[u64]) -> Option<TaggedVal> {
        self.run_compiled(self.exprs.get(name)?, slots)
    }

    pub fn run_stmts_with(&self, key: &str, slots: &[u64]) -> Option<TaggedVal> {
        self.run_compiled(self.stmts.get(key)?, slots)
    }

    /// `base` with a handler's values (or a watch's `prev`) in its
    /// parameter pairs.
    pub fn build_stmt_slots(&self, key: &str, base: &[u64], params: &[TaggedVal]) -> Vec<u64> {
        let mut slots = base.to_vec();
        if let Some(&pair_idx) = self.handler_param_slots.get(key) {
            for (i, tv) in params.iter().enumerate() {
                let off = (pair_idx as usize + i) * 2;
                if slots.len() <= off + 1 {
                    slots.resize(off + 2, 0);
                }
                slots[off] = tv.tag;
                slots[off + 1] = tv.data;
            }
        }
        slots
    }

    pub fn call_fn_with_slots(&self, name: &str, slots: &[u64]) -> Option<TaggedVal> {
        self.run_compiled(self.exprs.get(name)?, slots)
    }

    pub fn call_fn(&self, name: &str, extra: &[TaggedVal]) -> Option<TaggedVal> {
        let e = self.exprs.get(name)?;
        let mut slots = self.layout.flat.clone();
        slots.resize(self.slot_capacity_pairs() as usize * 2, 0);
        for (i, tv) in extra.iter().enumerate() {
            let off = (self.host_slots as usize + i) * 2;
            slots[off] = tv.tag;
            slots[off + 1] = tv.data;
        }
        self.run_compiled(e, &slots)
    }

    fn run_compiled(&self, e: &CompiledExpr, slots: &[u64]) -> Option<TaggedVal> {
        let f: ExprFn = unsafe { std::mem::transmute(e.ptr) };
        Some(unsafe { f(slots.as_ptr()) })
    }

    fn note_fallback(&mut self, name: &str, reason: &str) {
        self.vm_fallback.insert(name.to_string());
        *self.fallback_reasons.entry(reason.to_string()).or_insert(0) += 1;
    }

    fn make_sig(&mut self) -> Signature {
        let ptr_ty = self.module.target_config().pointer_type();
        let mut sig = self.module.make_signature();
        sig.params.push(AbiParam::new(ptr_ty));
        sig.returns.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        sig
    }

    fn compile_expr_code(
        &mut self,
        label: &str,
        code: &[Inst],
        name_to_idx: &HashMap<String, u32>,
        host_slots: u32,
        jit_fns: &HashMap<String, FuncId>,
        host_funcs: &HostFuncs,
    ) -> Option<(CompiledExpr, FuncId)> {
        let sig = self.make_sig();
        let func_id = self
            .module
            .declare_function(label, Linkage::Local, &sig)
            .ok()?;
        let ptr_ty = self.module.target_config().pointer_type();

        let mut ctx = self.module.make_context();
        ctx.func.signature = sig;
        let mut fb_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);

        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);

        let slots_ptr = builder.block_params(entry)[0];
        let mut locals = super::locals::JitLocals::default();
        let (tag, data) = lower_insts(
            code,
            name_to_idx,
            slots_ptr,
            ptr_ty,
            host_slots,
            jit_fns,
            host_funcs,
            &self.tables,
            &mut locals,
            &mut self.module,
            &mut builder,
        )?;
        builder.ins().return_(&[tag, data]);
        builder.finalize();

        self.module.define_function(func_id, &mut ctx).ok()?;
        Some((
            CompiledExpr {
                func_id,
                ptr: std::ptr::null(),
            },
            func_id,
        ))
    }

    /// Compile a statement body. `params` arrive in the scratch slots from
    /// `host_slots` on and are copied into locals at entry, because a call
    /// from the body passes its own arguments through the same slots.
    /// `self_name` makes the function callable from its own body.
    #[allow(clippy::too_many_arguments)]
    fn compile_fn_stmts(
        &mut self,
        label: &str,
        body: &[IrStmt],
        name_to_idx: &HashMap<String, u32>,
        host_slots: u32,
        params: &[String],
        self_name: Option<&str>,
        jit_fns: &HashMap<String, FuncId>,
        host_funcs: &HostFuncs,
    ) -> Option<(CompiledExpr, FuncId)> {
        let sig = self.make_sig();
        let func_id = self
            .module
            .declare_function(label, Linkage::Local, &sig)
            .ok()?;
        let mut callable = jit_fns.clone();
        if let Some(name) = self_name {
            callable.insert(name.to_string(), func_id);
        }
        let ptr_ty = self.module.target_config().pointer_type();

        let mut ctx = self.module.make_context();
        ctx.func.signature = sig;
        let mut fb_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);

        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);

        let slots_ptr = builder.block_params(entry)[0];
        let mut locals = super::locals::JitLocals::default();
        for (i, param) in params.iter().enumerate() {
            let pair =
                super::emit::load_tagged(slots_ptr, host_slots + i as u32, ptr_ty, &mut builder);
            locals.set(param, pair, &mut builder);
        }
        let (tag, data) = lower_stmts(
            body,
            name_to_idx,
            slots_ptr,
            ptr_ty,
            host_slots,
            &callable,
            host_funcs,
            &self.tables,
            &mut locals,
            &mut self.module,
            &mut builder,
        )?;
        builder.ins().return_(&[tag, data]);
        builder.finalize();

        self.module.define_function(func_id, &mut ctx).ok()?;
        Some((
            CompiledExpr {
                func_id,
                ptr: std::ptr::null(),
            },
            func_id,
        ))
    }
}

/// Whether a `LazyIf` in `code` reads a reactive node, so the node's
/// dependencies vary with the branch taken.
fn has_dynamic_deps(
    code: &[Inst],
    nodes: &HashMap<String, u32>,
    reactive_fns: &HashSet<&str>,
) -> bool {
    code.iter().any(|inst| match inst {
        Inst::LazyIf {
            then_branch,
            else_branch,
        } => {
            let mut loads = HashSet::new();
            collect_lazy_if_loads_rec(then_branch, &mut loads);
            collect_lazy_if_loads_rec(else_branch, &mut loads);
            loads.iter().any(|name| nodes.contains_key(name))
                || calls_reactive(then_branch, reactive_fns)
                || calls_reactive(else_branch, reactive_fns)
        }
        Inst::ShortAnd(inner) | Inst::ShortOr(inner) => {
            has_dynamic_deps(inner, nodes, reactive_fns)
        }
        _ => false,
    })
}

/// Whether `code` calls an `rfn`, however deep in its conditional parts.
fn calls_reactive(code: &[Inst], reactive_fns: &HashSet<&str>) -> bool {
    code.iter().any(|inst| match inst {
        Inst::Call { name, .. } => reactive_fns.contains(name.as_str()),
        Inst::LazyIf {
            then_branch,
            else_branch,
        } => calls_reactive(then_branch, reactive_fns) || calls_reactive(else_branch, reactive_fns),
        Inst::ShortAnd(inner) | Inst::ShortOr(inner) => calls_reactive(inner, reactive_fns),
        _ => false,
    })
}

fn collect_lazy_if_loads_rec(code: &[Inst], set: &mut HashSet<String>) {
    for inst in code {
        match inst {
            Inst::Load(name) | Inst::LoadLocal { name, .. } => {
                set.insert(name.clone());
            }
            Inst::LazyIf {
                then_branch,
                else_branch,
            } => {
                collect_lazy_if_loads_rec(then_branch, set);
                collect_lazy_if_loads_rec(else_branch, set);
            }
            Inst::ShortAnd(inner) | Inst::ShortOr(inner) => collect_lazy_if_loads_rec(inner, set),
            _ => {}
        }
    }
}

/// Every name `stmts` loads (including inside nested code and blocks).
fn loads_in_stmts(stmts: &[IrStmt], set: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            IrStmt::Assign { expr, .. } | IrStmt::Let { expr, .. } => loads_in_code(expr, set),
            IrStmt::AssignPlace {
                target, path, expr, ..
            } => {
                set.insert(target.clone());
                for code in path.iter().filter_map(|step| step.code()) {
                    loads_in_code(code, set);
                }
                loads_in_code(expr, set);
            }
            IrStmt::Expr { code } => loads_in_code(code, set),
            IrStmt::Emit { args, .. } | IrStmt::EmitMember { args, .. } => {
                for code in args {
                    loads_in_code(code, set);
                }
            }
            IrStmt::Return { expr: arg } => {
                if let Some(code) = arg {
                    loads_in_code(code, set);
                }
            }
            IrStmt::If {
                cond,
                then_body,
                else_body,
            } => {
                loads_in_code(cond, set);
                loads_in_stmts(then_body, set);
                if let Some(body) = else_body {
                    loads_in_stmts(body, set);
                }
            }
            IrStmt::While { cond, body } => {
                loads_in_code(cond, set);
                loads_in_stmts(body, set);
            }
            IrStmt::For { iter, body, .. } => {
                loads_in_code(iter, set);
                loads_in_stmts(body, set);
            }
            IrStmt::Break | IrStmt::Continue => {}
        }
    }
}

fn loads_in_code(code: &[Inst], set: &mut HashSet<String>) {
    collect_lazy_if_loads_rec(code, set);
    for inst in code {
        if let Inst::Block(stmts) = inst {
            loads_in_stmts(stmts, set);
        }
    }
}

/// Whether `stmts` contain a `break` or `continue` (at any depth).
fn stmts_leave_loop(stmts: &[IrStmt]) -> bool {
    stmts.iter().any(|s| match s {
        IrStmt::Break | IrStmt::Continue => true,
        IrStmt::If {
            then_body,
            else_body,
            ..
        } => {
            stmts_leave_loop(then_body) || else_body.as_deref().is_some_and(|b| stmts_leave_loop(b))
        }
        IrStmt::While { body, .. } | IrStmt::For { body, .. } => stmts_leave_loop(body),
        _ => false,
    })
}

/// Whether `stmts` assign a part of a value (`p.x = v`, `xs[i] += v`) at
/// any depth; the VM runs those.
fn stmts_assign_place(stmts: &[IrStmt]) -> bool {
    fn code_has(code: &[Inst]) -> bool {
        code.iter().any(|inst| match inst {
            Inst::Block(block) => stmts_assign_place(block),
            Inst::LazyIf {
                then_branch,
                else_branch,
            } => code_has(then_branch) || code_has(else_branch),
            Inst::ShortAnd(inner) | Inst::ShortOr(inner) => code_has(inner),
            _ => false,
        })
    }
    stmts.iter().any(|stmt| match stmt {
        IrStmt::AssignPlace { .. } => true,
        IrStmt::Assign { expr, .. } | IrStmt::Let { expr, .. } | IrStmt::Expr { code: expr } => {
            code_has(expr)
        }
        IrStmt::Emit { args, .. } | IrStmt::EmitMember { args, .. } => {
            args.iter().any(|code| code_has(code))
        }
        IrStmt::Return { expr } => expr.as_ref().is_some_and(|code| code_has(code)),
        IrStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            code_has(cond)
                || stmts_assign_place(then_body)
                || else_body.as_ref().is_some_and(|b| stmts_assign_place(b))
        }
        IrStmt::While { cond, body } => code_has(cond) || stmts_assign_place(body),
        IrStmt::For { iter, body, .. } => code_has(iter) || stmts_assign_place(body),
        IrStmt::Break | IrStmt::Continue => false,
    })
}

/// Whether `stmts` contain an `emit` (at any depth).
fn stmts_emit(stmts: &[IrStmt]) -> bool {
    stmts.iter().any(|s| match s {
        IrStmt::Emit { .. } | IrStmt::EmitMember { .. } => true,
        IrStmt::If {
            then_body,
            else_body,
            ..
        } => stmts_emit(then_body) || else_body.as_deref().is_some_and(|b| stmts_emit(b)),
        IrStmt::While { body, .. } | IrStmt::For { body, .. } => stmts_emit(body),
        _ => false,
    })
}

/// Whether `stmts` assign a reactive node inside `if`/`while`/`for`.
fn nested_node_assignment(stmts: &[IrStmt], nodes: &HashMap<String, u32>, nested: bool) -> bool {
    stmts.iter().any(|s| match s {
        IrStmt::Assign { target, .. } => nested && nodes.contains_key(target),
        IrStmt::If {
            then_body,
            else_body,
            ..
        } => {
            nested_node_assignment(then_body, nodes, true)
                || else_body
                    .as_deref()
                    .is_some_and(|b| nested_node_assignment(b, nodes, true))
        }
        IrStmt::While { body, .. } | IrStmt::For { body, .. } => {
            nested_node_assignment(body, nodes, true)
        }
        _ => false,
    })
}

/// Whether `stmts` assign a reactive node anywhere, including inside block
/// expressions.
fn stmts_assign_node(stmts: &[IrStmt], nodes: &HashMap<String, u32>) -> bool {
    fn code_assigns(code: &[Inst], nodes: &HashMap<String, u32>) -> bool {
        code.iter().any(|inst| match inst {
            Inst::LazyIf {
                then_branch,
                else_branch,
            } => code_assigns(then_branch, nodes) || code_assigns(else_branch, nodes),
            Inst::ShortAnd(inner) | Inst::ShortOr(inner) => code_assigns(inner, nodes),
            Inst::Block(block) => stmts_assign_node(block, nodes),
            _ => false,
        })
    }
    stmts.iter().any(|stmt| match stmt {
        IrStmt::Assign { target, expr, .. } => {
            nodes.contains_key(target) || code_assigns(expr, nodes)
        }
        IrStmt::AssignPlace {
            target, path, expr, ..
        } => {
            nodes.contains_key(target)
                || code_assigns(expr, nodes)
                || path
                    .iter()
                    .filter_map(|step| step.code())
                    .any(|code| code_assigns(code, nodes))
        }
        IrStmt::Let { expr, .. } | IrStmt::Expr { code: expr } => code_assigns(expr, nodes),
        IrStmt::Emit { args, .. } | IrStmt::EmitMember { args, .. } => {
            args.iter().any(|code| code_assigns(code, nodes))
        }
        IrStmt::Return { expr: arg } => arg.as_ref().is_some_and(|code| code_assigns(code, nodes)),
        IrStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            code_assigns(cond, nodes)
                || stmts_assign_node(then_body, nodes)
                || else_body
                    .as_ref()
                    .is_some_and(|b| stmts_assign_node(b, nodes))
        }
        IrStmt::While { cond, body } => code_assigns(cond, nodes) || stmts_assign_node(body, nodes),
        IrStmt::For { iter, body, .. } => {
            code_assigns(iter, nodes) || stmts_assign_node(body, nodes)
        }
        IrStmt::Break | IrStmt::Continue => false,
    })
}

/// Names assigned at the top level of `stmts` (the ones read back after a
/// compiled handler runs).
fn top_level_targets(stmts: &[IrStmt], set: &mut HashSet<String>) {
    for stmt in stmts {
        if let IrStmt::Assign { target, .. } = stmt {
            set.insert(target.clone());
        }
    }
}

/// Whether `stmts` call one of `names`, at any depth.
fn stmts_call_any(stmts: &[IrStmt], names: &HashSet<&str>) -> bool {
    fn code_calls(code: &[Inst], names: &HashSet<&str>) -> bool {
        code.iter().any(|inst| match inst {
            Inst::Call { name, .. } => names.contains(name.as_str()),
            Inst::LazyIf {
                then_branch,
                else_branch,
            } => code_calls(then_branch, names) || code_calls(else_branch, names),
            Inst::ShortAnd(inner) | Inst::ShortOr(inner) => code_calls(inner, names),
            Inst::Block(block) => stmts_call_any(block, names),
            _ => false,
        })
    }
    stmts.iter().any(|stmt| match stmt {
        IrStmt::Assign { expr, .. } | IrStmt::Let { expr, .. } | IrStmt::Expr { code: expr } => {
            code_calls(expr, names)
        }
        IrStmt::AssignPlace { path, expr, .. } => {
            code_calls(expr, names)
                || path
                    .iter()
                    .filter_map(|step| step.code())
                    .any(|code| code_calls(code, names))
        }
        IrStmt::Emit { args, .. } | IrStmt::EmitMember { args, .. } => {
            args.iter().any(|code| code_calls(code, names))
        }
        IrStmt::Return { expr: arg } => arg.as_ref().is_some_and(|code| code_calls(code, names)),
        IrStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            code_calls(cond, names)
                || stmts_call_any(then_body, names)
                || else_body.as_ref().is_some_and(|b| stmts_call_any(b, names))
        }
        IrStmt::While { cond, body } => code_calls(cond, names) || stmts_call_any(body, names),
        IrStmt::For { iter, body, .. } => code_calls(iter, names) || stmts_call_any(body, names),
        IrStmt::Break | IrStmt::Continue => false,
    })
}
