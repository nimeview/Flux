//! Calls: of user functions, the library, and the library's functions that
//! take a function (`map`, `filter`, `reduce`, ...).

use crate::graph::RuntimeValue;
use crate::vm::debug_assert_vm;

use super::flat::FlatStack;
use super::values::display_fn_name;
use super::{Executor, Function};

/// A function value, found once and then called any number of times.
pub(super) struct Callback<'a> {
    name: &'a str,
    /// A closure's captures, which its function takes after its own parameters.
    captured: &'a [RuntimeValue],
    /// Its number, unless it is a library function, and registers to run it on.
    flat: Option<(usize, FlatStack)>,
}

impl Executor {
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

    /// A name with no value at run time: a host gave too few values, or a
    /// compiler bug. An internal error, rather than going on with `()`.
    pub(super) fn unbound(&mut self, name: &str) {
        self.raise(flux_value::ArithError::Internal);
        if let Some(trap) = self.trap.as_mut() {
            trap.detail
                .get_or_insert_with(|| format!("unbound name `{}`", name.replace('\0', "")));
        }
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
            .filter(|f| f.params.len() == argc + captured.len())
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
            if self.calls_here::<{ super::flat::COUNTING }>(&self.flat, *index) {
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
        if let Some((index, stack)) = &mut callback.flat {
            // `calls_here` has counted the call.
            if self.compiled.ready(*index) && self.call_depth < flux_value::MAX_CALL_DEPTH {
                self.call_depth += 1;
                let value = self.run_compiled_on(stack, *index, args, callback.captured);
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

    fn run_user_fn(&mut self, name: &str, func: &Function, args: &[RuntimeValue]) -> RuntimeValue {
        // Compiled code does not report what it reads, and a derived value being
        // tracked depends on the reads of what it calls.
        // While some value is stale, compiled code could read its old slot.
        let reads_graph = self.reactive_stale() && self.graph_readers.contains(name);
        // A component's code reads the receiver's members, which compiled
        // code does not know.
        let first = self.compiled.has(func.index);
        if !first && !self.vm_only && !self.is_tracking() && !reads_graph && self.receiver.is_none()
        {
            match self
                .backend
                .try_call_fn(name, args, &self.graph, self.call_depth)
            {
                Some(Ok(result)) => return result,
                Some(Err(_)) => self.replay_on_vm(),
                None => {}
            }
        }
        if let Some(param) = func.params.get(args.len()) {
            self.unbound(param);
            self.push_trace_frame(display_fn_name(name), None);
            return RuntimeValue::Unit;
        }
        self.run_flat(func.index, &args[..func.params.len()])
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
