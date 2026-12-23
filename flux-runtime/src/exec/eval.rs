//! Stack-machine expression evaluation and function dispatch (including the
//! higher-order builtins `map` / `filter` / `reduce` that call back into user code).

use flux_ir::Inst;

use crate::graph::RuntimeValue;
use crate::vm::{
    debug_assert_vm, is_bound, resolve_load, stack_pop, stack_pop_opt, stack_pop_opt_with,
    stack_pop_with,
};

use flux_value::NumOp;

use super::flat::FlatStack;
use super::values::{
    arith_binop, cmp, display_fn_name, eq_binop, extract_variant_payload, index_value, to_runtime,
    variant_tag_eq,
};
use super::{Executor, FlowControl, Function, Locals};

/// A function value, found once and then called any number of times.
pub(super) struct Callback<'a> {
    name: &'a str,
    /// A closure's captures, which its function takes after its own parameters.
    captured: &'a [RuntimeValue],
    /// Its flat code's number, if it has any, and registers to run it on.
    flat: Option<(usize, FlatStack)>,
}

impl Executor {
    pub(super) fn eval_expr(&mut self, code: &[Inst], locals: &mut Locals) -> RuntimeValue {
        // Reuse an operand stack: allocating one per expression dominated
        // tight loops.
        let mut stack = self.stack_pool.pop().unwrap_or_default();
        let value = self.eval_on_stack(code, locals, &mut stack);
        stack.clear();
        self.stack_pool.push(stack);
        value
    }

    fn eval_on_stack(
        &mut self,
        code: &[Inst],
        locals: &mut Locals,
        stack: &mut Vec<RuntimeValue>,
    ) -> RuntimeValue {
        for inst in code {
            // A runtime error aborts evaluation; nested evaluations (calls,
            // short-circuit operands) surface here on the next instruction.
            if self.trap.is_some() || self.pending_flow.is_some() {
                return RuntimeValue::Unit;
            }
            match inst {
                Inst::Const(v) => stack.push(to_runtime(v)),
                Inst::Load(name) => match self.load_global(name) {
                    Some(v) => stack.push(v),
                    None => return self.unbound(name),
                },
                // Locals are never reactive dependencies; an unbound slot
                // reads the name as a global, like `Load`.
                Inst::LoadLocal { slot, name } => match locals.get(*slot) {
                    Some(v) => stack.push(v.clone()),
                    None => match self.load_global(name) {
                        Some(v) => stack.push(v),
                        None => return self.unbound(name),
                    },
                },
                Inst::Block(stmts) => {
                    let (value, flow) = self.run_stmts_flow(stmts, locals);
                    if self.trap.is_some() {
                        return RuntimeValue::Unit;
                    }
                    if flow != FlowControl::None {
                        // Unwinds to the statement that holds this expression.
                        self.pending_flow = Some((value, flow));
                        return RuntimeValue::Unit;
                    }
                }
                Inst::Index => {
                    let index = stack_pop(stack, "Index index");
                    let base = stack_pop(stack, "Index array");
                    match index_value(&base, &index) {
                        Ok(v) => stack.push(v),
                        Err(e) => {
                            self.raise(e);
                            return RuntimeValue::Unit;
                        }
                    }
                }
                Inst::Try => match stack_pop(stack, "Try") {
                    RuntimeValue::Ok(v) | RuntimeValue::Option(Some(v)) => stack.push(*v),
                    // `Err(e)` / `None` is the function's result.
                    failed => {
                        self.pending_flow = Some((failed, FlowControl::Return));
                        return RuntimeValue::Unit;
                    }
                },
                Inst::Member(name) => {
                    let handle = stack_pop(stack, "Member instance");
                    let value = self.read_member(&handle, name);
                    stack.push(value);
                }
                Inst::Construct { template, argc } => {
                    let at = stack.len().saturating_sub(*argc);
                    let args = stack.split_off(at);
                    let value = self.construct(*template as usize, args);
                    stack.push(value);
                }
                Inst::CallMember { name, argc } => {
                    let at = stack.len().saturating_sub(*argc);
                    let args = stack.split_off(at);
                    let value = self.call_member(name, &args);
                    stack.push(value);
                }
                Inst::Take(name) => match self.load_global(name) {
                    Some(v) => stack.push(v),
                    None => return self.unbound(name),
                },
                Inst::TakeLocal { slot, name } => match locals.take(*slot) {
                    Some(v) => stack.push(v),
                    None => match self.load_global(name) {
                        Some(v) => stack.push(v),
                        None => return self.unbound(name),
                    },
                },
                Inst::Add | Inst::Sub | Inst::Mul | Inst::Div | Inst::Rem => {
                    let op = match inst {
                        Inst::Add => NumOp::Add,
                        Inst::Sub => NumOp::Sub,
                        Inst::Mul => NumOp::Mul,
                        Inst::Div => NumOp::Div,
                        _ => NumOp::Rem,
                    };
                    if let Err(e) = arith_binop(stack, op) {
                        self.raise(e);
                        return RuntimeValue::Unit;
                    }
                }
                Inst::Neg => {
                    let v = stack_pop(stack, "Neg");
                    match flux_value::negate(&v) {
                        Ok(n) => stack.push(n),
                        Err(e) => {
                            self.raise(e);
                            return RuntimeValue::Unit;
                        }
                    }
                }
                Inst::BitAnd | Inst::BitOr | Inst::BitXor | Inst::Shl | Inst::Shr => {
                    let op = match inst {
                        Inst::BitAnd => flux_value::BitOp::And,
                        Inst::BitOr => flux_value::BitOp::Or,
                        Inst::BitXor => flux_value::BitOp::Xor,
                        Inst::Shl => flux_value::BitOp::Shl,
                        _ => flux_value::BitOp::Shr,
                    };
                    let b = stack_pop(stack, "bit rhs");
                    let a = stack_pop(stack, "bit lhs");
                    match flux_value::bitwise(op, &a, &b) {
                        Ok(v) => stack.push(v),
                        Err(e) => {
                            self.raise(e);
                            return RuntimeValue::Unit;
                        }
                    }
                }
                Inst::BitNot => {
                    let v = stack_pop(stack, "BitNot");
                    match flux_value::bit_not(&v) {
                        Ok(n) => stack.push(n),
                        Err(e) => {
                            self.raise(e);
                            return RuntimeValue::Unit;
                        }
                    }
                }
                Inst::Not => {
                    let v = stack_pop(stack, "Not");
                    if let Some(b) = v.as_bool() {
                        stack.push(RuntimeValue::Bool(!b));
                    } else {
                        debug_assert_vm(false, &format!("Not: expected bool value, got {v:?}"));
                    }
                }
                Inst::CmpEq => eq_binop(stack, false),
                Inst::CmpNe => eq_binop(stack, true),
                Inst::CmpLt => cmp(stack, |o| o.is_lt()),
                Inst::CmpLe => cmp(stack, |o| o.is_le()),
                Inst::CmpGt => cmp(stack, |o| o.is_gt()),
                Inst::CmpGe => cmp(stack, |o| o.is_ge()),
                Inst::ShortAnd(right) => {
                    let a = stack_pop(stack, "ShortAnd lhs")
                        .as_bool()
                        .unwrap_or_else(|| {
                            debug_assert_vm(false, "ShortAnd: expected bool on stack");
                            false
                        });
                    if a {
                        stack.push(self.eval_expr(right, locals));
                    } else {
                        stack.push(RuntimeValue::Bool(false));
                    }
                }
                Inst::ShortOr(right) => {
                    let a = stack_pop(stack, "ShortOr lhs")
                        .as_bool()
                        .unwrap_or_else(|| {
                            debug_assert_vm(false, "ShortOr: expected bool on stack");
                            false
                        });
                    if a {
                        stack.push(RuntimeValue::Bool(true));
                    } else {
                        stack.push(self.eval_expr(right, locals));
                    }
                }
                Inst::LazyIf {
                    then_branch,
                    else_branch,
                } => {
                    let cond = stack_pop(stack, "LazyIf cond")
                        .as_bool()
                        .unwrap_or_else(|| {
                            debug_assert_vm(false, "LazyIf: expected bool condition");
                            false
                        });
                    if cond {
                        stack.push(self.eval_expr(then_branch, locals));
                    } else {
                        stack.push(self.eval_expr(else_branch, locals));
                    }
                }
                Inst::Select => {
                    let else_v = stack_pop_opt(stack, "Select else");
                    let then_v = stack_pop_opt(stack, "Select then");
                    let cond = stack_pop(stack, "Select cond")
                        .as_bool()
                        .unwrap_or_else(|| {
                            debug_assert_vm(false, "Select: expected bool condition");
                            false
                        });
                    let picked = if cond { then_v } else { else_v };
                    if let Some(v) = picked {
                        stack.push(v);
                    } else {
                        debug_assert_vm(false, "Select: missing branch value on stack");
                    }
                }
                Inst::CallValue { argc } => {
                    let args = stack.split_off(stack.len().saturating_sub(*argc));
                    let callee = stack_pop(stack, "CallValue function");
                    let Some(mut callback) = self.callback(&callee, args.len()) else {
                        debug_assert_vm(false, &format!("CallValue: not a function: {callee:?}"));
                        self.raise(flux_value::ArithError::Internal);
                        return RuntimeValue::Unit;
                    };
                    let result = self.call_callback(&mut callback, &args);
                    self.done_with(callback);
                    if self.trap.is_some() || self.pending_flow.is_some() {
                        return RuntimeValue::Unit;
                    }
                    stack.push(result);
                }
                Inst::Call { name, argc } | Inst::CallOnSource { name, argc, .. } => {
                    debug_assert_vm(stack.len() >= *argc, "stack underflow in Call arguments");
                    let mut args = stack.split_off(stack.len().saturating_sub(*argc));
                    // `xs = push(xs, v)` on a source: if the source still holds
                    // this array, it lets go, so the call below changes it in
                    // place; the assignment stores the result back. (No code
                    // runs in between that could read the source.)
                    if let Inst::CallOnSource { source, .. } = inst {
                        self.release_source(source, args.first());
                    }
                    // `base with { x: v }`: `(base, "x", v, ...)`; the struct
                    // is copied only if something else holds it.
                    if name == flux_ir::WITH_FIELDS {
                        let mut parts = args.into_iter();
                        let mut base = parts.next().unwrap_or(RuntimeValue::Unit);
                        if let RuntimeValue::UserStruct(s) = &mut base {
                            let fields = &mut std::sync::Arc::make_mut(s).fields;
                            while let (Some(RuntimeValue::String(field)), Some(value)) =
                                (parts.next(), parts.next())
                            {
                                fields.insert(&field, value);
                            }
                        } else {
                            debug_assert_vm(false, &format!("`with` on {base:?}"));
                        }
                        stack.push(base);
                        continue;
                    }
                    // Builtin `push` on an array: append in place. `make_mut`
                    // copies only if the array is still shared, so value
                    // semantics are unchanged.
                    if name == "push" && args.len() == 2 && !self.functions.contains_key(name) {
                        if let [RuntimeValue::Array(_), _] = args.as_slice() {
                            let value = args.pop().unwrap_or(RuntimeValue::Unit);
                            if let Some(RuntimeValue::Array(mut items)) = args.pop() {
                                if items.len() as u64 >= flux_value::MAX_COLLECTION_LEN {
                                    self.raise(flux_value::ArithError::AllocationLimit);
                                    return RuntimeValue::Unit;
                                }
                                std::sync::Arc::make_mut(&mut items).push(value);
                                stack.push(RuntimeValue::Array(items));
                            }
                            continue;
                        }
                    }
                    // Builtin `set` on an array: replace in place (copy only if
                    // shared), like `push`.
                    if name == "set" && args.len() == 3 && !self.functions.contains_key(name) {
                        if let [RuntimeValue::Map(_), _, _] = args.as_slice() {
                            let value = args.pop().unwrap_or(RuntimeValue::Unit);
                            let key_value = args.pop().unwrap_or(RuntimeValue::Unit);
                            if let (Some(RuntimeValue::Map(mut entries)), Some(key)) =
                                (args.pop(), flux_value::MapKey::of(&key_value))
                            {
                                if !entries.contains_key(&key)
                                    && entries.len() as u64 >= flux_value::MAX_COLLECTION_LEN
                                {
                                    self.raise(flux_value::ArithError::AllocationLimit);
                                    return RuntimeValue::Unit;
                                }
                                std::sync::Arc::make_mut(&mut entries)
                                    .insert(key, (key_value, value));
                                stack.push(RuntimeValue::Map(entries));
                            }
                            continue;
                        }
                        if let [RuntimeValue::Array(_), _, _] = args.as_slice() {
                            let value = args.pop().unwrap_or(RuntimeValue::Unit);
                            let index = args.pop().and_then(|i| i.as_int());
                            if let Some(RuntimeValue::Array(mut items)) = args.pop() {
                                let Some(i) = index
                                    .and_then(|i| usize::try_from(i).ok())
                                    .filter(|&i| i < items.len())
                                else {
                                    self.raise(flux_value::ArithError::IndexOutOfBounds);
                                    return RuntimeValue::Unit;
                                };
                                std::sync::Arc::make_mut(&mut items)[i] = value;
                                stack.push(RuntimeValue::Array(items));
                            }
                            continue;
                        }
                    }
                    let result = self.call_function(name, &args);
                    stack.push(result);
                }
                Inst::Cast { ty } => {
                    let val = stack_pop_with(stack, || format!("Cast as {ty}"));
                    match flux_value::cast(&val, ty) {
                        Ok(v) => stack.push(v),
                        Err(e) => {
                            self.raise(e);
                            return RuntimeValue::Unit;
                        }
                    }
                }
                Inst::MakeArray(count) => {
                    let mut items = Vec::with_capacity(*count);
                    for i in 0..*count {
                        items.push(stack_pop_with(stack, || format!("MakeArray element {i}")));
                    }
                    items.reverse();
                    stack.push(RuntimeValue::array(items));
                }
                Inst::EnumTagEq(variant) => {
                    let val = stack_pop_opt_with(stack, || format!("EnumTagEq `{variant}`"));
                    let matches = variant_tag_eq(val.as_ref(), variant);
                    stack.push(RuntimeValue::Bool(matches));
                }
                Inst::VariantTagEq(variant) => {
                    let val = stack_pop_opt_with(stack, || format!("VariantTagEq `{variant}`"));
                    let matches = variant_tag_eq(val.as_ref(), variant);
                    stack.push(RuntimeValue::Bool(matches));
                }
                Inst::VariantPayloadGet { field } => {
                    let val = stack_pop_opt(stack, "VariantPayloadGet");
                    let extracted = extract_variant_payload(val.as_ref(), field.as_deref());
                    stack.push(extracted);
                }
                Inst::BindLocal { name, slot } => {
                    let val = stack_pop_with(stack, || format!("BindLocal `{name}`"));
                    locals.set(*slot, val);
                }
                Inst::MakeUserEnum {
                    type_name,
                    variant,
                    has_payload,
                } => {
                    let payload = if *has_payload { stack.pop() } else { None };
                    stack.push(RuntimeValue::user_enum(*type_name, *variant, payload));
                }
                Inst::MakeUserStruct { type_name, fields } => {
                    if stack.len() < fields.len() {
                        debug_assert_vm(
                            false,
                            &format!("MakeUserStruct `{type_name}`: stack underflow"),
                        );
                    }
                    let start = stack.len().saturating_sub(fields.len());
                    let built = flux_value::Fields::from_pairs(
                        fields.iter().copied().zip(stack.drain(start..)),
                    );
                    stack.push(RuntimeValue::user_struct(*type_name, built));
                }
                Inst::MakeClosure { name, captures } => {
                    let start = stack.len().saturating_sub(*captures);
                    let captured = stack.split_off(start);
                    stack.push(RuntimeValue::Closure(std::sync::Arc::new(
                        flux_value::ClosureValue {
                            function: name.as_str().into(),
                            captured,
                        },
                    )));
                }
                Inst::FieldGet(field) => {
                    let val = stack_pop_with(stack, || format!("FieldGet `{field}`"));
                    if let RuntimeValue::UserStruct(s) = val {
                        match s.fields.get(field) {
                            Some(v) => stack.push(v.clone()),
                            None => {
                                debug_assert_vm(
                                    false,
                                    &format!("FieldGet: field `{field}` not found on struct"),
                                );
                                stack.push(RuntimeValue::Unit);
                            }
                        }
                    } else {
                        debug_assert_vm(
                            false,
                            &format!("FieldGet `{field}`: expected UserStruct, got {val:?}"),
                        );
                        stack.push(RuntimeValue::Unit);
                    }
                }
            }
        }
        match stack.pop() {
            Some(v) => v,
            None => {
                debug_assert_vm(
                    !code.is_empty(),
                    "expression bytecode finished with empty stack",
                );
                RuntimeValue::Unit
            }
        }
    }

    /// A name with no value at run time is a compiler bug: stop with an
    /// internal error rather than continue with `()`.
    /// A binding, function, or builtin by name, recording a reactive read;
    /// `None` if nothing has that name.
    fn load_global(&mut self, name: &str) -> Option<RuntimeValue> {
        // A component's member: the receiver's.
        if self.receiver.is_some() && name.starts_with("__live_") {
            if let Some(id) = self.member_node(name) {
                self.record_dep(id);
                self.refresh(id);
                return Some(self.graph.get(id).clone());
            }
        }
        // One lookup serves the dependency record, the refresh, and the read.
        if let Some(&id) = self.graph.name_to_id.get(name) {
            self.record_dep(id);
            self.refresh(id);
            return Some(self.graph.get(id).clone());
        }
        is_bound(name, &self.graph, &self.functions)
            .then(|| resolve_load(name, &self.graph, &self.functions))
    }

    /// Empties source `name` if it holds the same array or map as `arg`.
    fn release_source(&mut self, name: &str, arg: Option<&RuntimeValue>) {
        if let Some(id) = self.resolve_node(name) {
            self.let_go(id, arg);
        }
    }

    pub(super) fn let_go(&mut self, id: crate::graph::NodeId, arg: Option<&RuntimeValue>) {
        let held = &mut self.graph.nodes[id.0 as usize].value;
        let same = match (&*held, arg) {
            (RuntimeValue::Array(a), Some(RuntimeValue::Array(b))) => std::sync::Arc::ptr_eq(a, b),
            (RuntimeValue::Map(a), Some(RuntimeValue::Map(b))) => std::sync::Arc::ptr_eq(a, b),
            _ => false,
        };
        if same {
            *held = RuntimeValue::Unit;
        }
    }

    pub(super) fn unbound(&mut self, name: &str) -> RuntimeValue {
        debug_assert_vm(false, &format!("unbound name `{name}` at runtime"));
        self.raise(flux_value::ArithError::Internal);
        if let Some(trap) = self.trap.as_mut() {
            trap.detail
                .get_or_insert_with(|| format!("unbound name `{}`", name.replace('\0', "")));
        }
        RuntimeValue::Unit
    }

    /// The function that `value` is, ready to be called with `argc` arguments.
    pub(super) fn callback<'a>(
        &mut self,
        value: &'a RuntimeValue,
        argc: usize,
    ) -> Option<Callback<'a>> {
        let (name, captured) = match value {
            RuntimeValue::String(name) => (name.as_str(), &[][..]),
            RuntimeValue::Closure(closure) => (&*closure.function, &closure.captured[..]),
            _ => return None,
        };
        let flat = self
            .functions
            .get(name)
            .filter(|f| self.flat.has(f.index) && f.params.len() == argc + captured.len())
            .map(|f| f.index);
        Some(Callback {
            name,
            captured,
            flat: flat.map(|index| (index, self.flat_stacks.pop().unwrap_or_default())),
        })
    }

    /// Keeps what `callback` ran on for the next one.
    fn done_with(&mut self, callback: Callback<'_>) {
        if let Some((_, stack)) = callback.flat {
            self.keep_flat_stack(stack);
        }
    }

    pub(super) fn call_callback(
        &mut self,
        callback: &mut Callback<'_>,
        args: &[RuntimeValue],
    ) -> RuntimeValue {
        if let Some((index, stack)) = &mut callback.flat {
            if self.calls_here(&self.flat, *index) {
                if self.call_depth >= flux_value::MAX_CALL_DEPTH {
                    self.raise(flux_value::ArithError::CallDepthExceeded);
                    return RuntimeValue::Unit;
                }
                self.call_depth += 1;
                let value = self.run_flat_on(stack, *index, args, callback.captured);
                self.call_depth -= 1;
                return value;
            }
        }
        if callback.captured.is_empty() {
            return self.call_function(callback.name, args);
        }
        let mut all = Vec::with_capacity(args.len() + callback.captured.len());
        all.extend_from_slice(args);
        all.extend_from_slice(callback.captured);
        self.call_function(callback.name, &all)
    }

    pub(crate) fn call_function(&mut self, name: &str, args: &[RuntimeValue]) -> RuntimeValue {
        // A user function first: one hash lookup, where the library checks
        // below compare the name with dozens of others. No user function
        // shares a library function's name (lowering renames it).
        if let Some(func) = self.functions.get(name) {
            let func = std::sync::Arc::clone(func);
            return self.call_user(name, &func, args);
        }
        // Higher-order builtins are handled here so they can invoke user functions/closures.
        if flux_std::is_hof(name) {
            // Room for the calls it makes, checked once for all of them.
            return stacker::maybe_grow(64 * 1024, 2 * 1024 * 1024, || self.call_hof(name, args));
        }

        if let Some(host_name) = name.strip_prefix(flux_ir::EXTERN_PREFIX) {
            return self.call_host(host_name, args);
        }
        if flux_std::is_timer_fn(name) {
            return self.call_timer(name, args);
        }
        if flux_std::is_builtin_fn(name) {
            return self.call_library(name, args);
        }
        // A user function: no user function shares a library function's
        // name (lowering renames it).
        if let Some(func) = self.functions.get(name) {
            let func = std::sync::Arc::clone(func);
            return self.call_user(name, &func, args);
        }
        debug_assert_vm(
            false,
            &format!("call to undefined function `{name}` at runtime"),
        );
        RuntimeValue::Unit
    }

    /// Calls a library function that takes a function.
    fn call_hof(&mut self, name: &str, args: &[RuntimeValue]) -> RuntimeValue {
        let (at, argc) = if name == "reduce" { (2, 2) } else { (1, 1) };
        let mut callback = args.get(at).and_then(|f| self.callback(f, argc));
        let result = self.call_hof_with(name, args, callback.as_mut());
        if let Some(callback) = callback {
            self.done_with(callback);
        }
        result
    }

    fn call_hof_with(
        &mut self,
        name: &str,
        args: &[RuntimeValue],
        callback: Option<&mut Callback<'_>>,
    ) -> RuntimeValue {
        match name {
            "map" => {
                let arr = match args.first() {
                    Some(RuntimeValue::Array(a)) => a.clone(),
                    other => {
                        debug_assert_vm(
                            false,
                            &format!("map: expected Array as first argument, got {other:?}"),
                        );
                        return RuntimeValue::Unit;
                    }
                };
                let Some(callback) = callback else {
                    debug_assert_vm(
                        false,
                        &format!(
                            "map: expected a function as second argument, got {:?}",
                            args.get(1)
                        ),
                    );
                    return RuntimeValue::Array(arr);
                };
                let mut result = Vec::with_capacity(arr.len());
                for item in arr.iter() {
                    result.push(self.call_callback(callback, std::slice::from_ref(item)));
                    // A failure (or `exit`) stops the loop: no later call runs.
                    if self.trap.is_some() {
                        return RuntimeValue::Unit;
                    }
                }
                RuntimeValue::array(result)
            }
            "filter" => {
                let arr = match args.first() {
                    Some(RuntimeValue::Array(a)) => a.clone(),
                    other => {
                        debug_assert_vm(
                            false,
                            &format!("filter: expected Array as first argument, got {other:?}"),
                        );
                        return RuntimeValue::Unit;
                    }
                };
                let callback = match callback {
                    Some(callback) => callback,
                    None => {
                        let filtered = arr
                            .iter()
                            .filter(|v| match v {
                                RuntimeValue::Bool(b) => *b,
                                v if v.as_int().is_some() => v.as_int().unwrap() != 0,
                                _ => false,
                            })
                            .cloned()
                            .collect();
                        return RuntimeValue::array(filtered);
                    }
                };
                let mut result = Vec::new();
                for item in arr.iter() {
                    let keep = self
                        .call_callback(callback, std::slice::from_ref(item))
                        .as_bool()
                        .unwrap_or(false);
                    if self.trap.is_some() {
                        return RuntimeValue::Unit;
                    }
                    if keep {
                        result.push(item.clone());
                    }
                }
                RuntimeValue::array(result)
            }
            "reduce" => {
                let arr = match args.first() {
                    Some(RuntimeValue::Array(a)) => a.clone(),
                    other => {
                        debug_assert_vm(
                            false,
                            &format!("reduce: expected Array as first argument, got {other:?}"),
                        );
                        return RuntimeValue::Unit;
                    }
                };
                let Some(callback) = callback else {
                    debug_assert_vm(false, "reduce: expected a function as third argument");
                    return RuntimeValue::Unit;
                };
                let init = args.get(1).cloned().unwrap_or(RuntimeValue::Unit);
                let mut acc = init;
                for item in arr.iter() {
                    acc = self.call_callback(callback, &[acc, item.clone()]);
                    if self.trap.is_some() {
                        return RuntimeValue::Unit;
                    }
                }
                acc
            }
            _ => self.call_method_hof(name, args, callback),
        }
    }

    /// Calls a library function that calls nothing back.
    pub(super) fn call_library(&mut self, name: &str, args: &[RuntimeValue]) -> RuntimeValue {
        match flux_std::call_builtin_checked(name, args) {
            Some(Ok(result)) => result,
            Some(Err(e)) => {
                self.raise(e);
                RuntimeValue::Unit
            }
            None => {
                debug_assert_vm(
                    false,
                    &format!("builtin `{name}` returned None (invalid arguments?)"),
                );
                RuntimeValue::Unit
            }
        }
    }

    pub(super) fn call_user(
        &mut self,
        name: &str,
        func: &std::sync::Arc<Function>,
        args: &[RuntimeValue],
    ) -> RuntimeValue {
        // Deep recursion is a language error, not a native stack overflow.
        if self.call_depth >= flux_value::MAX_CALL_DEPTH {
            self.raise(flux_value::ArithError::CallDepthExceeded);
            return RuntimeValue::Unit;
        }
        self.call_depth += 1;
        // An interpreted call takes a few KB of native stack; grow it on the
        // heap when it runs low, so the depth limit holds on any thread.
        // An `act fn` called outside a batch is one.
        let opened = func.act && self.begin_batch();
        let result = stacker::maybe_grow(64 * 1024, 2 * 1024 * 1024, || {
            self.run_user_fn(name, func, args)
        });
        self.end_batch(opened);
        self.call_depth -= 1;
        result
    }

    #[cold]
    #[inline(never)]
    fn note_call_failure(&mut self, name: &str) {
        self.push_trace_frame(display_fn_name(name), None);
    }

    fn run_user_fn(&mut self, name: &str, func: &Function, args: &[RuntimeValue]) -> RuntimeValue {
        // Compiled code does not report what it reads, and a derived value being
        // tracked depends on the reads of what it calls.
        // While some value is stale, compiled code could read its old slot.
        let reads_graph = self.reactive_stale() && self.graph_readers.contains(name);
        // A component's code reads the receiver's members, which compiled
        // code does not know.
        if !self.vm_only && !self.is_tracking() && !reads_graph && self.receiver.is_none() {
            match self
                .backend
                .try_call_fn(name, args, &self.graph, self.call_depth)
            {
                Some(Ok(result)) => return result,
                Some(Err(_)) => self.replay_on_vm(),
                None => {}
            }
        }
        if self.flat.has(func.index) && args.len() == func.params.len() {
            return self.run_flat(func.index, args);
        }
        let mut locals = self.locals_pool.pop().unwrap_or_default();
        // Parameters are slots `0..n`.
        for (slot, arg) in (0..func.params.len() as u32).zip(args.iter()) {
            locals.set(slot, arg.clone());
        }
        let (value, _) = self.run_stmts_flow(&func.body, &mut locals);
        if self.trap.is_some() {
            self.note_call_failure(name);
        }
        locals.clear();
        if self.locals_pool.len() < super::LOCALS_POOL_LIMIT {
            self.locals_pool.push(locals);
        }
        value
    }
}

impl Executor {
    /// The library methods that call a function argument: `xs.find(f)`,
    /// `xs.any(f)`, `xs.all(f)`, `xs.sorted_by(key)`, and `map`, `and_then`,
    /// `map_err` on `Option` and `Result`.
    fn call_method_hof(
        &mut self,
        name: &str,
        args: &[RuntimeValue],
        callback: Option<&mut Callback<'_>>,
    ) -> RuntimeValue {
        let Some(callback) = callback else {
            debug_assert_vm(false, &format!("{name:?}: expected a function argument"));
            return RuntimeValue::Unit;
        };
        let mut call = |this: &mut Self, value: &RuntimeValue| {
            this.call_callback(callback, std::slice::from_ref(value))
        };
        let items = match args.first() {
            Some(RuntimeValue::Array(items)) => Some(items.clone()),
            _ => None,
        };
        match (name, args.first()) {
            ("\0find", _) => {
                for item in items.iter().flat_map(|xs| xs.iter()) {
                    let hit = call(self, item).as_bool().unwrap_or(false);
                    if self.trap.is_some() {
                        return RuntimeValue::Unit;
                    }
                    if hit {
                        return RuntimeValue::Option(Some(Box::new(item.clone())));
                    }
                }
                RuntimeValue::Option(None)
            }
            ("\0any" | "\0all", _) => {
                let want = name == "\0any";
                for item in items.iter().flat_map(|xs| xs.iter()) {
                    let hit = call(self, item).as_bool().unwrap_or(false);
                    if self.trap.is_some() {
                        return RuntimeValue::Unit;
                    }
                    if hit == want {
                        return RuntimeValue::Bool(want);
                    }
                }
                RuntimeValue::Bool(!want)
            }
            // Stable: equal keys keep their order.
            ("\0sorted_by", _) => {
                let xs = items.map(|xs| xs.to_vec()).unwrap_or_default();
                let mut keyed = Vec::with_capacity(xs.len());
                for item in xs {
                    let key = call(self, &item);
                    if self.trap.is_some() {
                        return RuntimeValue::Unit;
                    }
                    keyed.push((key, item));
                }
                keyed.sort_by(|a, b| flux_std::methods::order(&a.0, &b.0));
                RuntimeValue::array(keyed.into_iter().map(|(_, item)| item).collect())
            }
            ("\0map_value", Some(RuntimeValue::Option(Some(v)))) => {
                RuntimeValue::Option(Some(Box::new(call(self, v))))
            }
            ("\0map_value", Some(RuntimeValue::Ok(v))) => RuntimeValue::Ok(Box::new(call(self, v))),
            ("\0and_then", Some(RuntimeValue::Option(Some(v))))
            | ("\0and_then", Some(RuntimeValue::Ok(v))) => call(self, v),
            ("\0map_err", Some(RuntimeValue::Err(e))) => RuntimeValue::Err(Box::new(call(self, e))),
            // `None` and `Err` pass through `map`/`and_then`; `Ok` through `map_err`.
            ("\0map_value" | "\0and_then" | "\0map_err", Some(other)) => other.clone(),
            _ => RuntimeValue::Unit,
        }
    }
}
