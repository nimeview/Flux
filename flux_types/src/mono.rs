//! Generic function monomorphization (v0.4).

use std::collections::HashMap;

use flux_diagnostics::{span_to_miette, DiagnosticBag, FluxError, SourceId};
use flux_hir::{
    HirExpr, HirFn, HirItem, HirParam, HirProgram, HirStmt, HirType, Symbol, SymbolId, SymbolKind,
};

use crate::types::Type;

/// Diagnostics take their [`SourceId`] from the offending span, so errors in
/// imported modules point at their own file; `_source` is the root's id.
pub fn monomorphize_program(
    program: &mut HirProgram,
    _source: SourceId,
    diagnostics: &mut DiagnosticBag,
) {
    crate::check::prepare_closures(program, _source);
    let mut generic_fns = program.generic_fns.clone();
    if generic_fns.is_empty() {
        for item in &program.items {
            if let HirItem::Fn(f) = item {
                if !f.type_params.is_empty() {
                    if let Some(name) = program.names.get(&f.name) {
                        generic_fns.insert(
                            name.clone(),
                            flux_hir::GenericFnTemplate {
                                type_params: f.type_params.clone(),
                                fn_item: f.clone(),
                            },
                        );
                    }
                }
            }
        }
    }
    report_unknown_bounds(program, diagnostics);
    if generic_fns.is_empty() {
        return;
    }

    let mut state = Specializations {
        next_id: program.names.keys().map(|id| id.0).max().unwrap_or(0) + 1,
        done: HashMap::new(),
    };
    let mut reachable_names = std::collections::HashSet::new();
    collect_generic_calls(program, &generic_fns, &mut reachable_names);
    let mut generic_names: Vec<_> = reachable_names.into_iter().collect();
    generic_names.sort();

    // Each pass can expose calls inside newly specialized functions. Rebuild
    // symbol types and repeat until every reachable generic call is rewritten.
    // The cap protects against unbounded polymorphic recursion (for example,
    // a generic function that recursively wraps its type in another array).
    const MAX_MONOMORPHIZATION_PASSES: usize = 256;
    for pass in 0..MAX_MONOMORPHIZATION_PASSES {
        crate::check::prepare_closures(program, _source);
        let mut created_specialization = false;
        // A call that cannot be inferred yet may be once an argument's own
        // generic call is specialized (`id(apply(1, |x| x + 1))`): its
        // errors count only if a pass makes no progress.
        let mut pending = DiagnosticBag::new();

        for base_name in &generic_names {
            let Some(template) = generic_fns.get(base_name) else {
                continue;
            };
            let symbol_types = collect_symbol_types(program);
            let calls = collect_all_call_sites(program, base_name);
            let expected = expected_types(program, &symbol_types);

            for (args, span) in calls {
                if args.len() != template.fn_item.params.len() {
                    diagnostics.push(crate::check::wrong_arg_count(
                        Some(&flux_hir::display_path(base_name)),
                        crate::check::count(template.fn_item.params.len(), "argument"),
                        args.len(),
                        None,
                        span,
                    ));
                    continue;
                }
                let mut call_diagnostics = DiagnosticBag::new();
                let inferred = infer_generic_substitutions(
                    &template.fn_item,
                    &template.type_params,
                    &args,
                    &symbol_types,
                    program,
                    _source,
                    &mut call_diagnostics,
                    expected.get(&span),
                );
                let Some(substitutions) = inferred else {
                    pending.extend(call_diagnostics);
                    pending.push(FluxError::TypeMismatchWithHelp {
                        expected: format!(
                            "type arguments for `{}` from its arguments or from where the call is",
                            flux_hir::display_path(base_name)
                        ),
                        found: "type arguments that nothing fixes".into(),
                        span: span_to_miette(span),
                        source_id: span.source,
                        help: "give the call's place a type, as in `let xs: [Int] = empty()`, or pass arguments of known types".into(),
                    });
                    continue;
                };
                diagnostics.extend(call_diagnostics);
                let Some(concrete) = args
                    .iter()
                    .map(|arg| infer_mono_type(arg, &symbol_types, program))
                    .collect::<Option<Vec<_>>>()
                else {
                    pending.push(FluxError::TypeMismatch {
                        expected: "concrete, inferable generic arguments".into(),
                        found: "an expression whose type cannot be inferred here".into(),
                        span: span_to_miette(span),
                        source_id: span.source,
                    });
                    continue;
                };
                let generic_types: Vec<Type> = template
                    .type_params
                    .iter()
                    .filter_map(|name| substitutions.get(name).cloned())
                    .collect();
                let inst_name = match specialize(
                    program,
                    template,
                    base_name,
                    &generic_types,
                    span,
                    &mut state,
                    diagnostics,
                ) {
                    Specialized::Done { name, created, .. } => {
                        created_specialization |= created;
                        name
                    }
                    Specialized::Unmet => continue,
                    Specialized::Limit => return,
                };
                REWRITE_AT.with(|at| at.set(Some(span)));
                rewrite_matching_calls(program, base_name, &inst_name, &concrete, &symbol_types);
                REWRITE_AT.with(|at| at.set(None));
            }
        }

        match specialize_methods(program, &generic_fns, &mut state, _source, diagnostics) {
            Some(created) => created_specialization |= created,
            None => return,
        }
        if !created_specialization {
            for error in pending.errors {
                diagnostics.push(error);
            }
            for warning in pending.warnings {
                diagnostics.push_warning(warning);
            }
            crate::check::prepare_closures(program, _source);
            break;
        }
        if pass + 1 == MAX_MONOMORPHIZATION_PASSES {
            if let Some(template) = generic_names.first().and_then(|name| generic_fns.get(name)) {
                diagnostics.push(FluxError::TypeMismatch {
                    expected: "finite generic specialization".into(),
                    found: "monomorphization exceeded 256 passes".into(),
                    span: span_to_miette(template.fn_item.span),
                    source_id: template.fn_item.span.source,
                });
            }
        }
    }
}

/// Passes alone do not bound the work: types grow with every pass, and a
/// function can specialize itself in several ways at once.
const MAX_SPECIALIZATIONS: usize = 1024;
const MAX_SPECIALIZED_TYPE_DEPTH: usize = 32;

/// The specializations made so far, by template and type arguments.
struct Specializations {
    next_id: u32,
    done: HashMap<(String, String), (String, SymbolId)>,
}

enum Specialized {
    /// The specialization's name and symbol, and whether it is new.
    Done {
        name: String,
        symbol: SymbolId,
        created: bool,
    },
    /// A type argument lacks a trait its bound names (reported).
    Unmet,
    /// Too many specializations, or types nested too deep (reported).
    Limit,
}

/// The specialization of `template` for `generic_types` (its type
/// parameters' arguments, in order), made if it is new.
fn specialize(
    program: &mut HirProgram,
    template: &flux_hir::GenericFnTemplate,
    base_name: &str,
    generic_types: &[Type],
    span: flux_diagnostics::Span,
    state: &mut Specializations,
    diagnostics: &mut DiagnosticBag,
) -> Specialized {
    let suffix = generic_types
        .iter()
        .map(|ty| ty.key())
        .collect::<Vec<_>>()
        .join("_");
    let key = (base_name.to_string(), suffix.clone());
    if let Some((name, symbol)) = state.done.get(&key) {
        return Specialized::Done {
            name: name.clone(),
            symbol: *symbol,
            created: false,
        };
    }
    if !bounds_hold(
        program,
        template,
        base_name,
        generic_types,
        span,
        diagnostics,
    ) {
        return Specialized::Unmet;
    }
    let deepest = generic_types.iter().map(type_depth).max().unwrap_or(0);
    if state.done.len() >= MAX_SPECIALIZATIONS || deepest > MAX_SPECIALIZED_TYPE_DEPTH {
        diagnostics.push(FluxError::TypeMismatch {
            expected: "finite generic specialization".into(),
            found: format!(
                "`{}` needs more than {MAX_SPECIALIZATIONS} specializations or types nested more than {MAX_SPECIALIZED_TYPE_DEPTH} levels",
                flux_hir::display_path(base_name)
            ),
            span: span_to_miette(template.fn_item.span),
            source_id: template.fn_item.span.source,
        });
        return Specialized::Limit;
    }
    let readable_name = format!("{base_name}_{suffix}");
    // A user may declare `id_Int` alongside `id[T]`. Generated
    // functions must never silently reuse that unrelated symbol.
    let inst_name = if program.names.values().any(|name| name == &readable_name) {
        format!("\0flux_mono_{}_{readable_name}", state.next_id)
    } else {
        readable_name
    };
    let sym = SymbolId(state.next_id);
    state.next_id += 1;
    state.done.insert(key, (inst_name.clone(), sym));
    program.specialized_from.insert(sym, template.fn_item.name);
    program.names.insert(sym, inst_name.clone());
    if let Some(template_symbol) = program.symbols.get(&template.fn_item.name).cloned() {
        program.symbols.insert(
            sym,
            Symbol {
                id: sym,
                name: inst_name.clone(),
                kind: SymbolKind::Function {
                    reactive: template.fn_item.reactive,
                },
                span: template_symbol.span,
            },
        );
    }
    // A `mut self` method's specializations change their receiver too.
    if program.mut_methods.contains(&template.fn_item.name) {
        program.mut_methods.insert(sym);
    }
    let mut subst: HashMap<&str, HirType> = HashMap::new();
    for (param, ty) in template.type_params.iter().zip(generic_types.iter()) {
        subst.insert(param.as_str(), type_to_hir_type(ty, span));
    }
    let mut inst = instantiate_fn(&template.fn_item, sym, &subst);
    inst.type_params.clear();
    remap_instantiated_symbols(&mut inst, &subst, program, &mut state.next_id);
    program.items.push(HirItem::Fn(inst));
    Specialized::Done {
        name: inst_name,
        symbol: sym,
        created: true,
    }
}

/// Whether `generic_types` have the traits `template`'s bounds name;
/// reports E031 for each that does not.
fn bounds_hold(
    program: &HirProgram,
    template: &flux_hir::GenericFnTemplate,
    base_name: &str,
    generic_types: &[Type],
    span: flux_diagnostics::Span,
    diagnostics: &mut DiagnosticBag,
) -> bool {
    let Some(bounds) = program.type_bounds.get(&template.fn_item.name) else {
        return true;
    };
    let mut ok = true;
    for bound in bounds {
        let Some(i) = template.type_params.iter().position(|p| p == &bound.param) else {
            continue;
        };
        let Some(ty) = generic_types.get(i) else {
            continue;
        };
        for (trait_name, _) in &bound.traits {
            if !has_trait(program, ty, trait_name) {
                ok = false;
                let shown = flux_hir::display_path(trait_name);
                diagnostics.push(FluxError::UnsatisfiedBound {
                    ty: ty.display(),
                    trait_name: shown.to_string(),
                    function: function_label(base_name),
                    param: bound.param.clone(),
                    help: bound_help(ty, &shown),
                    span: span_to_miette(span),
                    source_id: span.source,
                });
            }
        }
    }
    ok
}

/// The type each call's place expects, by the call's span: an annotated
/// `let` or binding, a function's result (its last value and `return`), a
/// parameter of a known type, a struct field, an assignment to a typed
/// variable, and the branches of an `if` or `match` in such a place.
fn expected_types(
    program: &HirProgram,
    symbols: &HashMap<SymbolId, Type>,
) -> HashMap<flux_diagnostics::Span, Type> {
    let mut walk = ExpectedWalk {
        program,
        symbols,
        out: HashMap::new(),
        ret: None,
    };
    for item in &program.items {
        match item {
            HirItem::Fn(f) if f.type_params.is_empty() => {
                walk.ret = f.ret.as_ref().and_then(|t| walk.concrete(t));
                let ret = walk.ret.clone();
                walk.block(&f.body, ret);
            }
            HirItem::Binding(b) => {
                walk.ret = None;
                let ty = b.ty.as_ref().and_then(|t| walk.concrete(t));
                walk.expr(&b.value, ty);
            }
            _ => {}
        }
    }
    walk.out
}

struct ExpectedWalk<'a> {
    program: &'a HirProgram,
    symbols: &'a HashMap<SymbolId, Type>,
    out: HashMap<flux_diagnostics::Span, Type>,
    /// The enclosing function's declared result.
    ret: Option<Type>,
}

impl ExpectedWalk<'_> {
    /// `ty` as a type, if it names no type parameter.
    fn concrete(&self, ty: &HirType) -> Option<Type> {
        let t = hir_type_to_mono_type(ty, self.program)?;
        (!mentions_var(&t)).then_some(t)
    }

    /// `tail`: what the block's last value is expected to be.
    fn block(&mut self, block: &flux_hir::HirBlock, tail: Option<Type>) {
        let last = block.stmts.len().saturating_sub(1);
        for (i, stmt) in block.stmts.iter().enumerate() {
            let at_end = i == last;
            match stmt {
                HirStmt::Let(l) => {
                    let ty = l.ty.as_ref().and_then(|t| self.concrete(t));
                    self.expr(&l.value, ty);
                }
                HirStmt::Assign(a) => {
                    let ty = if a.path.is_empty() {
                        self.symbols.get(&a.name).map(|t| match t {
                            Type::Cell(inner) | Type::Read(inner) => (**inner).clone(),
                            other => other.clone(),
                        })
                    } else {
                        None
                    };
                    self.expr(&a.value, ty);
                }
                HirStmt::Return(r) => {
                    if let Some(v) = &r.value {
                        self.expr(v, self.ret.clone());
                    }
                }
                HirStmt::Expr(e) => self.expr(e, if at_end { tail.clone() } else { None }),
                HirStmt::If(i) => self.if_stmt(i, if at_end { tail.clone() } else { None }),
                HirStmt::While(w) => {
                    self.expr(&w.cond, None);
                    self.block(&w.body, None);
                }
                HirStmt::For(f) => {
                    self.expr(&f.iter, None);
                    self.block(&f.body, None);
                }
                _ => {}
            }
        }
    }

    fn if_stmt(&mut self, i: &flux_hir::HirIf, tail: Option<Type>) {
        self.expr(&i.cond, None);
        self.block(&i.then_branch, tail.clone());
        match &i.else_branch {
            Some(flux_hir::HirElse::If(inner)) => self.if_stmt(inner, tail),
            Some(flux_hir::HirElse::Block(b)) => self.block(b, tail),
            None => {}
        }
    }

    fn expr(&mut self, expr: &HirExpr, expected: Option<Type>) {
        match expr {
            HirExpr::Call { callee, args, span } => {
                if let Some(t) = expected {
                    self.out.insert(*span, t);
                }
                // A non-generic function's parameters say what its
                // arguments should be.
                let params = match callee.as_ref() {
                    HirExpr::Ident { symbol, .. } => {
                        self.program.items.iter().find_map(|item| match item {
                            HirItem::Fn(f) if f.name == *symbol && f.type_params.is_empty() => {
                                Some(f.params.iter().map(|p| self.concrete(&p.ty)).collect())
                            }
                            _ => None,
                        })
                    }
                    _ => None,
                };
                let params: Vec<Option<Type>> = params.unwrap_or_default();
                if !matches!(callee.as_ref(), HirExpr::Ident { .. }) {
                    self.expr(callee, None);
                }
                for (i, arg) in args.iter().enumerate() {
                    self.expr(arg, params.get(i).cloned().flatten());
                }
            }
            HirExpr::If {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.expr(cond, None);
                self.expr(then_expr, expected.clone());
                self.expr(else_expr, expected);
            }
            HirExpr::Match {
                scrutinee, arms, ..
            } => {
                self.expr(scrutinee, None);
                for arm in arms {
                    if let Some(guard) = &arm.guard {
                        self.expr(guard, None);
                    }
                    self.block(&arm.body, None);
                    self.expr(&arm.expr, expected.clone());
                }
            }
            HirExpr::StructLit { name, fields, .. } => {
                let declared = match resolve_type_name(name, self.program) {
                    Some(Type::Struct { fields, .. }) => fields,
                    _ => Vec::new(),
                };
                for (field, value) in fields {
                    let ty = declared
                        .iter()
                        .find(|(n, _)| n == field)
                        .map(|(_, t)| t.clone())
                        .filter(|t| !mentions_var(t));
                    self.expr(value, ty);
                }
            }
            HirExpr::Array { elems, .. } => {
                let elem = match expected {
                    Some(Type::Array(e)) => Some(*e),
                    _ => None,
                };
                for e in elems {
                    self.expr(e, elem.clone());
                }
            }
            HirExpr::Binary { left, right, .. }
            | HirExpr::Index {
                base: left,
                index: right,
                ..
            } => {
                self.expr(left, None);
                self.expr(right, None);
            }
            HirExpr::Unary { expr: inner, .. }
            | HirExpr::Field { base: inner, .. }
            | HirExpr::Snap { expr: inner, .. }
            | HirExpr::Cast { expr: inner, .. }
            | HirExpr::ToText { expr: inner, .. }
            | HirExpr::Try { expr: inner, .. } => self.expr(inner, None),
            HirExpr::EnumVariant {
                payload: Some(p), ..
            } => self.expr(p, None),
            _ => {}
        }
    }
}

/// Whether `ty` mentions a type parameter.
fn mentions_var(ty: &Type) -> bool {
    match ty {
        Type::Var(_) => true,
        Type::Array(t) | Type::Option(t) | Type::Cell(t) | Type::Read(t) => mentions_var(t),
        Type::Result { ok, err } => mentions_var(ok) || mentions_var(err),
        Type::Map { key, value } => mentions_var(key) || mentions_var(value),
        Type::Tuple(elems) => elems.iter().any(mentions_var),
        Type::Struct { args, .. } | Type::Enum { args, .. } => args.iter().any(mentions_var),
        Type::Func { params, ret } => params.iter().any(mentions_var) || mentions_var(ret),
        _ => false,
    }
}

/// A call `base.method(args)`, to a method a generic impl may define.
struct MethodSite {
    base: HirExpr,
    method: String,
    args: Vec<HirExpr>,
    span: flux_diagnostics::Span,
}

/// Every `x.m(…)` call outside generic templates (their specializations are
/// items of their own).
fn method_sites(program: &HirProgram) -> Vec<MethodSite> {
    let mut out = Vec::new();
    let mut visit = |e: &HirExpr| {
        if let HirExpr::Call { callee, args, span } = e {
            if let HirExpr::Field { base, field, .. } = callee.as_ref() {
                out.push(MethodSite {
                    base: base.as_ref().clone(),
                    method: field.clone(),
                    args: args.clone(),
                    span: *span,
                });
            }
        }
    };
    for item in &program.items {
        match item {
            HirItem::Fn(f) if f.type_params.is_empty() => each_in_block(&f.body, &mut visit),
            HirItem::Binding(b) => each_expr(&b.value, &mut visit),
            HirItem::SourceAssign(a) => each_expr(&a.value, &mut visit),
            HirItem::Watch(w) => each_in_block(&w.body, &mut visit),
            HirItem::On(o) => each_in_block(&o.body, &mut visit),
            HirItem::InitIf(i) => each_in_if(i, &mut visit),
            _ => {}
        }
    }
    out
}

fn each_in_if(i: &flux_hir::HirIf, f: &mut dyn FnMut(&HirExpr)) {
    each_expr(&i.cond, f);
    each_in_block(&i.then_branch, f);
    match &i.else_branch {
        Some(flux_hir::HirElse::If(inner)) => each_in_if(inner, f),
        Some(flux_hir::HirElse::Block(b)) => each_in_block(b, f),
        None => {}
    }
}

fn each_in_block(block: &flux_hir::HirBlock, f: &mut dyn FnMut(&HirExpr)) {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Expr(e) => each_expr(e, f),
            HirStmt::Let(s) => each_expr(&s.value, f),
            HirStmt::Assign(a) => {
                for index in a.indices() {
                    each_expr(index, f);
                }
                each_expr(&a.value, f);
            }
            HirStmt::Return(r) => {
                if let Some(v) = &r.value {
                    each_expr(v, f);
                }
            }
            HirStmt::If(i) => each_in_if(i, f),
            HirStmt::While(w) => {
                each_expr(&w.cond, f);
                each_in_block(&w.body, f);
            }
            HirStmt::For(l) => {
                each_expr(&l.iter, f);
                each_in_block(&l.body, f);
            }
            HirStmt::Watch(w) => each_in_block(&w.body, f),
            HirStmt::On(o) => each_in_block(&o.body, f),
            HirStmt::Emit(e) => e.args.iter().for_each(|a| each_expr(a, f)),
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

fn each_expr(expr: &HirExpr, f: &mut dyn FnMut(&HirExpr)) {
    f(expr);
    match expr {
        HirExpr::Call { callee, args, .. } => {
            each_expr(callee, f);
            args.iter().for_each(|a| each_expr(a, f));
        }
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            each_expr(left, f);
            each_expr(right, f);
        }
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            each_expr(cond, f);
            each_expr(then_expr, f);
            each_expr(else_expr, f);
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            each_expr(scrutinee, f);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    each_expr(guard, f);
                }
                each_in_block(&arm.body, f);
                each_expr(&arm.expr, f);
            }
        }
        HirExpr::Unary { expr: inner, .. }
        | HirExpr::Field { base: inner, .. }
        | HirExpr::Snap { expr: inner, .. }
        | HirExpr::Cast { expr: inner, .. }
        | HirExpr::ToText { expr: inner, .. }
        | HirExpr::Try { expr: inner, .. } => each_expr(inner, f),
        HirExpr::Array { elems, .. } => elems.iter().for_each(|e| each_expr(e, f)),
        HirExpr::StructLit { fields, .. } => fields.iter().for_each(|(_, e)| each_expr(e, f)),
        HirExpr::EnumVariant {
            payload: Some(p), ..
        } => each_expr(p, f),
        _ => {}
    }
}

/// Specializes the methods of generic impls that `x.m(…)` calls reach: the
/// specialization for `Pair[Int]` is found by the tag `Pair[Int]`. Returns
/// whether it made a new one.
#[allow(clippy::too_many_arguments)]
fn specialize_methods(
    program: &mut HirProgram,
    generic_fns: &HashMap<String, flux_hir::GenericFnTemplate>,
    state: &mut Specializations,
    source: SourceId,
    diagnostics: &mut DiagnosticBag,
) -> Option<bool> {
    let mut created = false;
    let sites = method_sites(program);
    if sites.is_empty() {
        return Some(false);
    }
    let symbol_types = collect_symbol_types(program);
    for site in sites {
        let Some(receiver) = infer_mono_type(&site.base, &symbol_types, program) else {
            continue;
        };
        // `Empty.put(1)`: an instance not known here has no tag of its own;
        // the checker asks for an annotation.
        if crate::check::mentions_empty(&receiver) {
            continue;
        }
        let base_tag = crate::check::trait_dispatch_tag(&receiver);
        let Some(template_symbol) = program
            .trait_impls
            .get(&(base_tag, site.method.clone()))
            .copied()
        else {
            continue;
        };
        // A method with type parameters of its own (`fn map[U](self, …)`)
        // is specialized for each call, which then calls it directly; one
        // that has only its type's is found by the instance (`Pair[Int]`).
        let own = program.method_own_params.contains_key(&template_symbol);
        let key = if own {
            None
        } else {
            let Some(tag) = crate::generic::instance_tag(&receiver) else {
                continue;
            };
            let key = (tag, site.method.clone());
            if program.trait_impls.contains_key(&key) {
                continue;
            }
            Some(key)
        };
        let Some(base_name) = program.names.get(&template_symbol).cloned() else {
            continue;
        };
        let Some(template) = generic_fns.get(&base_name) else {
            continue;
        };
        let mut all_args = vec![site.base.clone()];
        all_args.extend(site.args.iter().cloned());
        let mut scratch = DiagnosticBag::new();
        let expected = expected_types(program, &symbol_types);
        let Some(substitutions) = infer_generic_substitutions(
            &template.fn_item,
            &template.type_params,
            &all_args,
            &symbol_types,
            program,
            source,
            &mut scratch,
            expected.get(&site.span),
        ) else {
            continue;
        };
        let generic_types: Vec<Type> = template
            .type_params
            .iter()
            .filter_map(|name| substitutions.get(name).cloned())
            .collect();
        match specialize(
            program,
            template,
            &base_name,
            &generic_types,
            site.span,
            state,
            diagnostics,
        ) {
            Specialized::Done {
                symbol,
                created: new,
                ..
            } => {
                created |= new;
                match key {
                    Some(key) => {
                        program.trait_impls.insert(key, symbol);
                    }
                    None => created |= rewrite_method_call(program, site.span, symbol),
                }
            }
            Specialized::Unmet => {}
            Specialized::Limit => return None,
        }
    }
    Some(created)
}

/// The call `recv.m(args)` at `at` as `to(recv, args)`. Whether it found it.
fn rewrite_method_call(program: &mut HirProgram, at: flux_diagnostics::Span, to: SymbolId) -> bool {
    let mut done = false;
    let mut visit = |e: &mut HirExpr| {
        if let HirExpr::Call { callee, args, span } = e {
            if *span == at {
                if let HirExpr::Field { base, .. } = callee.as_mut() {
                    let receiver = std::mem::replace(
                        base.as_mut(),
                        HirExpr::Bool {
                            value: false,
                            span: at,
                        },
                    );
                    args.insert(0, receiver);
                    **callee = HirExpr::Ident {
                        symbol: to,
                        span: at,
                    };
                    done = true;
                }
            }
        }
    };
    for item in &mut program.items {
        match item {
            HirItem::Fn(f) => each_in_block_mut(&mut f.body, &mut visit),
            HirItem::Binding(b) => each_expr_mut(&mut b.value, &mut visit),
            HirItem::SourceAssign(a) => each_expr_mut(&mut a.value, &mut visit),
            HirItem::Watch(w) => each_in_block_mut(&mut w.body, &mut visit),
            HirItem::On(o) => each_in_block_mut(&mut o.body, &mut visit),
            HirItem::InitIf(i) => each_in_if_mut(i, &mut visit),
            _ => {}
        }
    }
    done
}

fn each_in_if_mut(i: &mut flux_hir::HirIf, f: &mut dyn FnMut(&mut HirExpr)) {
    each_expr_mut(&mut i.cond, f);
    each_in_block_mut(&mut i.then_branch, f);
    match &mut i.else_branch {
        Some(flux_hir::HirElse::If(inner)) => each_in_if_mut(inner, f),
        Some(flux_hir::HirElse::Block(b)) => each_in_block_mut(b, f),
        None => {}
    }
}

fn each_in_block_mut(block: &mut flux_hir::HirBlock, f: &mut dyn FnMut(&mut HirExpr)) {
    for stmt in &mut block.stmts {
        match stmt {
            HirStmt::Expr(e) => each_expr_mut(e, f),
            HirStmt::Let(s) => each_expr_mut(&mut s.value, f),
            HirStmt::Assign(a) => {
                for index in a.indices_mut() {
                    each_expr_mut(index, f);
                }
                each_expr_mut(&mut a.value, f);
            }
            HirStmt::Return(r) => {
                if let Some(v) = &mut r.value {
                    each_expr_mut(v, f);
                }
            }
            HirStmt::If(i) => each_in_if_mut(i, f),
            HirStmt::While(w) => {
                each_expr_mut(&mut w.cond, f);
                each_in_block_mut(&mut w.body, f);
            }
            HirStmt::For(l) => {
                each_expr_mut(&mut l.iter, f);
                each_in_block_mut(&mut l.body, f);
            }
            HirStmt::Watch(w) => each_in_block_mut(&mut w.body, f),
            HirStmt::On(o) => each_in_block_mut(&mut o.body, f),
            HirStmt::Emit(e) => e.args.iter_mut().for_each(|a| each_expr_mut(a, f)),
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

fn each_expr_mut(expr: &mut HirExpr, f: &mut dyn FnMut(&mut HirExpr)) {
    f(expr);
    match expr {
        HirExpr::Call { callee, args, .. } => {
            each_expr_mut(callee, f);
            args.iter_mut().for_each(|a| each_expr_mut(a, f));
        }
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            each_expr_mut(left, f);
            each_expr_mut(right, f);
        }
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            each_expr_mut(cond, f);
            each_expr_mut(then_expr, f);
            each_expr_mut(else_expr, f);
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            each_expr_mut(scrutinee, f);
            for arm in arms {
                if let Some(guard) = &mut arm.guard {
                    each_expr_mut(guard, f);
                }
                each_in_block_mut(&mut arm.body, f);
                each_expr_mut(&mut arm.expr, f);
            }
        }
        HirExpr::Unary { expr: inner, .. }
        | HirExpr::Field { base: inner, .. }
        | HirExpr::Snap { expr: inner, .. }
        | HirExpr::Cast { expr: inner, .. }
        | HirExpr::ToText { expr: inner, .. }
        | HirExpr::Try { expr: inner, .. } => each_expr_mut(inner, f),
        HirExpr::Array { elems, .. } => elems.iter_mut().for_each(|e| each_expr_mut(e, f)),
        HirExpr::StructLit { fields, .. } => {
            fields.iter_mut().for_each(|(_, e)| each_expr_mut(e, f))
        }
        HirExpr::EnumVariant {
            payload: Some(p), ..
        } => each_expr_mut(p, f),
        _ => {}
    }
}

/// The library traits a bound can name, unless the program declares a
/// trait of that name.
const LIBRARY_TRAITS: [&str; 3] = ["Eq", "Ord", "Display"];

/// The library trait `name` is, if it is one (`\0lib:Ord` → `Ord`).
fn library_trait(name: &str) -> Option<&str> {
    name.strip_prefix(flux_hir::LIBRARY_TRAIT)
        .filter(|t| LIBRARY_TRAITS.contains(t))
}

/// A bound names a declared trait or a library one (E007 otherwise).
fn report_unknown_bounds(program: &HirProgram, diagnostics: &mut DiagnosticBag) {
    let mut bounds: Vec<_> = program.type_bounds.values().flatten().collect();
    bounds.sort_by_key(|b| b.traits.first().map(|(_, s)| (s.source.0, s.start)));
    for bound in bounds {
        for (name, span) in &bound.traits {
            if declared_trait(program, name).is_none() && library_trait(name).is_none() {
                diagnostics.push(FluxError::UnknownType {
                    name: flux_hir::display_path(name),
                    span: span_to_miette(*span),
                    source_id: span.source,
                    help: None,
                });
            }
        }
    }
}

/// The methods of the trait the program declares as `name`, if it does.
fn declared_trait<'a>(program: &'a HirProgram, name: &str) -> Option<&'a flux_hir::HirTrait> {
    program.items.iter().find_map(|item| match item {
        HirItem::Trait(t) if program.names.get(&t.name).map(String::as_str) == Some(name) => {
            Some(t)
        }
        _ => None,
    })
}

/// The names `ty`'s methods are found by: a generic instance's own
/// (`Pair[Int]`, its specializations) and its type's (`Pair`).
pub(crate) fn impl_tags(ty: &Type) -> Vec<String> {
    let mut tags = Vec::new();
    if let Some(tag) = crate::generic::instance_tag(ty) {
        tags.push(tag);
    }
    tags.push(crate::check::trait_dispatch_tag(ty));
    tags
}

/// Whether `ty` has `method`. A generic impl's method counts when `ty`'s
/// arguments meet the impl's bounds (`impl[T: Display] Display for Pair[T]`
/// gives `Pair[Int]` a `to_string`, not `Pair[fn() -> Int]`).
fn has_method(program: &HirProgram, ty: &Type, method: &str, trait_name: &str) -> bool {
    // An impl of that trait, not a method that only shares the name.
    let prefix = format!("__impl_{trait_name}_");
    impl_tags(ty).into_iter().any(|tag| {
        let Some(id) = program.trait_impls.get(&(tag, method.to_string())) else {
            return false;
        };
        let template = program.specialized_from.get(id).unwrap_or(id);
        if !program
            .names
            .get(template)
            .is_some_and(|n| n.starts_with(&prefix))
        {
            return false;
        }
        let Some(bounds) = program.type_bounds.get(id) else {
            return true;
        };
        let template_params = program.items.iter().find_map(|item| match item {
            HirItem::Fn(f) if f.name == *id => Some(f.type_params.clone()),
            _ => None,
        });
        let (Some(params), Type::Struct { args, .. } | Type::Enum { args, .. }) =
            (template_params, ty)
        else {
            return true;
        };
        bounds.iter().all(|bound| {
            let Some(arg) = params
                .iter()
                .position(|p| p == &bound.param)
                .and_then(|i| args.get(i))
            else {
                return true;
            };
            bound
                .traits
                .iter()
                .all(|(name, _)| has_trait(program, arg, name))
        })
    })
}

/// Whether `ty` has the trait `name`: a declared trait when the type has all
/// its methods; `Eq` when `==` can compare its values; `Ord` for numbers and
/// `String`; `Display` for library types, and for a user type with
/// `impl Display`.
fn has_trait(program: &HirProgram, ty: &Type, name: &str) -> bool {
    if ty.is_error() {
        return true;
    }
    if let Some(declared) = declared_trait(program, name) {
        return declared
            .methods
            .iter()
            .all(|(method, ..)| has_method(program, ty, method, name));
    }
    match library_trait(name).unwrap_or("") {
        "Eq" => comparable(program, ty, &mut Vec::new()),
        "Ord" => ty.is_integer() || ty.is_float() || *ty == Type::String,
        "Display" => displayable(program, ty),
        _ => false,
    }
}

/// Whether `==` can compare values of `ty`: none holds a function.
fn comparable(program: &HirProgram, ty: &Type, seen: &mut Vec<String>) -> bool {
    match ty {
        Type::Func { .. } => false,
        Type::Array(t) | Type::Option(t) | Type::Cell(t) | Type::Read(t) => {
            comparable(program, t, seen)
        }
        Type::Result { ok, err } => comparable(program, ok, seen) && comparable(program, err, seen),
        Type::Map { key, value } => {
            comparable(program, key, seen) && comparable(program, value, seen)
        }
        Type::Tuple(elems) => elems.iter().all(|t| comparable(program, t, seen)),
        Type::Struct { name, args, .. } | Type::Enum { name, args, .. } if !name.is_empty() => {
            // A type met again holds nothing new but its arguments
            // (`E[T] { Next(E[[T]]) }` grows them forever).
            if seen.contains(name) {
                return args.iter().all(|a| comparable(program, a, seen));
            }
            // `seen` is the path from the outer type: a sibling is new.
            seen.push(name.clone());
            let holds = comparable_named(program, name, args, seen);
            seen.pop();
            holds
        }
        Type::Struct { fields, .. } => fields.iter().all(|(_, t)| comparable(program, t, seen)),
        _ => true,
    }
}

fn comparable_named(
    program: &HirProgram,
    name: &str,
    args: &[Type],
    seen: &mut Vec<String>,
) -> bool {
    let Some(full) =
        resolve_type_name(name, program).map(|t| crate::generic::instantiate(&t, args))
    else {
        return true;
    };
    match &full {
        Type::Struct { fields, .. } => fields.iter().all(|(_, t)| comparable(program, t, seen)),
        Type::Enum { variants, .. } => variants
            .iter()
            .all(|(_, p)| p.as_ref().is_none_or(|p| comparable(program, p, seen))),
        _ => true,
    }
}

fn displayable(program: &HirProgram, ty: &Type) -> bool {
    match ty {
        Type::Func { .. } => false,
        Type::Array(t) | Type::Option(t) | Type::Cell(t) | Type::Read(t) => displayable(program, t),
        Type::Result { ok, err } => displayable(program, ok) && displayable(program, err),
        Type::Map { key, value } => displayable(program, key) && displayable(program, value),
        Type::Tuple(elems) => elems.iter().all(|t| displayable(program, t)),
        Type::Struct { name, .. } | Type::Enum { name, .. } if !name.is_empty() => {
            let display = format!("{}Display", flux_hir::LIBRARY_TRAIT);
            has_method(program, ty, "to_string", &display)
        }
        _ => true,
    }
}

/// How an E031 names the function that has the bound.
fn function_label(base_name: &str) -> String {
    match base_name.strip_prefix("__impl_") {
        Some(_) => "its generic impl".to_string(),
        None => flux_hir::display_path(base_name),
    }
}

fn bound_help(ty: &Type, trait_name: &str) -> String {
    if let Type::Struct { name, args, .. } | Type::Enum { name, args, .. } = ty {
        if !args.is_empty() {
            let name = flux_hir::display_path(name);
            return format!(
                "`{name}` has it through `impl[T] {trait_name} for {name}[T]`, and its type arguments must meet that impl's bounds"
            );
        }
    }
    match trait_name {
        "Eq" => "`Eq` holds for values `==` can compare; a function cannot be compared".into(),
        "Ord" => "`Ord` holds for numbers and `String`".into(),
        "Display" => format!(
            "give it one: `impl Display for {} {{ fn to_string(self) -> String {{ … }} }}`",
            ty.display()
        ),
        _ => format!(
            "implement it: `impl {trait_name} for {} {{ … }}`",
            ty.display()
        ),
    }
}

fn type_depth(ty: &Type) -> usize {
    match ty {
        Type::Array(inner) | Type::Option(inner) => 1 + type_depth(inner),
        Type::Result { ok, err } => 1 + type_depth(ok).max(type_depth(err)),
        Type::Map { key, value } => 1 + type_depth(key).max(type_depth(value)),
        Type::Tuple(elems) => 1 + elems.iter().map(type_depth).max().unwrap_or(0),
        // A generic type nests through its arguments (`Box[Box[Int]]`).
        Type::Struct { args, .. } | Type::Enum { args, .. } if !args.is_empty() => {
            1 + args.iter().map(type_depth).max().unwrap_or(0)
        }
        Type::Func { params, ret } => {
            1 + params
                .iter()
                .map(type_depth)
                .max()
                .unwrap_or(0)
                .max(type_depth(ret))
        }
        _ => 0,
    }
}

pub(crate) fn type_to_hir_type(ty: &Type, span: flux_diagnostics::Span) -> HirType {
    match ty {
        Type::Int => HirType::Named {
            name: "Int".into(),
            span,
        },
        Type::Float => HirType::Named {
            name: "Float".into(),
            span,
        },
        Type::Bool => HirType::Named {
            name: "Bool".into(),
            span,
        },
        Type::String => HirType::Named {
            name: "String".into(),
            span,
        },
        Type::Array(inner) => HirType::Array {
            inner: Box::new(type_to_hir_type(inner, span)),
            span,
        },
        Type::Option(inner) => HirType::Option {
            inner: Box::new(type_to_hir_type(inner, span)),
            span,
        },
        Type::Result { ok, err } => HirType::Result {
            ok: Box::new(type_to_hir_type(ok, span)),
            err: Box::new(type_to_hir_type(err, span)),
            span,
        },
        Type::Tuple(elems) => HirType::Generic {
            name: flux_hir::TUPLE.into(),
            args: elems.iter().map(|e| type_to_hir_type(e, span)).collect(),
            span,
        },
        Type::Map { key, value } => HirType::Generic {
            name: "Map".into(),
            args: vec![type_to_hir_type(key, span), type_to_hir_type(value, span)],
            span,
        },
        Type::Struct { name, args, .. } | Type::Enum { name, args, .. } if !args.is_empty() => {
            HirType::Generic {
                name: name.clone(),
                args: args.iter().map(|a| type_to_hir_type(a, span)).collect(),
                span,
            }
        }
        Type::Struct { name, .. } | Type::Enum { name, .. } => HirType::Named {
            name: name.clone(),
            span,
        },
        Type::Func { params, ret } => HirType::Function {
            params: params.iter().map(|p| type_to_hir_type(p, span)).collect(),
            ret: Some(Box::new(type_to_hir_type(ret, span))),
            span,
        },
        other => HirType::Named {
            name: other.key(),
            span,
        },
    }
}

fn normalize_mono_type(ty: Type) -> Type {
    match ty {
        Type::Int64 => Type::Int,
        Type::Float64 => Type::Float,
        Type::Array(inner) => Type::Array(Box::new(normalize_mono_type(*inner))),
        Type::Option(inner) => Type::Option(Box::new(normalize_mono_type(*inner))),
        Type::Result { ok, err } => Type::Result {
            ok: Box::new(normalize_mono_type(*ok)),
            err: Box::new(normalize_mono_type(*err)),
        },
        Type::Func { params, ret } => Type::Func {
            params: params.into_iter().map(normalize_mono_type).collect(),
            ret: Box::new(normalize_mono_type(*ret)),
        },
        Type::Tuple(elems) => Type::Tuple(elems.into_iter().map(normalize_mono_type).collect()),
        Type::Map { key, value } => Type::Map {
            key: Box::new(normalize_mono_type(*key)),
            value: Box::new(normalize_mono_type(*value)),
        },
        Type::Struct { name, args, fields } => Type::Struct {
            name,
            args: args.into_iter().map(normalize_mono_type).collect(),
            fields: fields
                .into_iter()
                .map(|(n, t)| (n, normalize_mono_type(t)))
                .collect(),
        },
        Type::Enum {
            name,
            args,
            variants,
        } => Type::Enum {
            name,
            args: args.into_iter().map(normalize_mono_type).collect(),
            variants: variants
                .into_iter()
                .map(|(n, p)| (n, p.map(normalize_mono_type)))
                .collect(),
        },
        other => other,
    }
}

fn infer_mono_type(
    expr: &HirExpr,
    symbols: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) -> Option<Type> {
    match expr {
        HirExpr::Int { .. } => Some(Type::Int),
        HirExpr::Float { .. } => Some(Type::Float),
        HirExpr::Bool { .. } => Some(Type::Bool),
        HirExpr::String { .. } => Some(Type::String),
        HirExpr::Ident { symbol, .. } => symbols
            .get(symbol)
            .cloned()
            .or_else(|| function_type(symbol, symbols, program)),
        HirExpr::Snap { expr, .. } => infer_mono_type(expr, symbols, program),
        HirExpr::Array { elems, .. } => {
            let first = elems.first()?;
            let mut elem = infer_mono_type(first, symbols, program)?;
            for e in elems.iter().skip(1) {
                elem = join_mono_types(&elem, &infer_mono_type(e, symbols, program)?)?;
            }
            Some(Type::Array(Box::new(elem)))
        }
        HirExpr::Unary { op, expr, .. } => {
            let inner = infer_mono_type(expr, symbols, program)?;
            match op {
                flux_syntax::UnaryOp::Neg if inner.is_integer() || inner.is_float() => Some(inner),
                flux_syntax::UnaryOp::Not if inner == Type::Bool => Some(Type::Bool),
                flux_syntax::UnaryOp::Not | flux_syntax::UnaryOp::BitNot if inner.is_integer() => {
                    Some(inner)
                }
                _ => None,
            }
        }
        HirExpr::Binary {
            op, left, right, ..
        } => {
            use flux_syntax::BinaryOp;
            let left = infer_mono_type(left, symbols, program)?;
            let right = infer_mono_type(right, symbols, program)?;
            match op {
                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::And
                | BinaryOp::Or => Some(Type::Bool),
                BinaryOp::Add if left == Type::String && right == Type::String => {
                    Some(Type::String)
                }
                _ if left == right => Some(left),
                _ => None,
            }
        }
        HirExpr::If {
            then_expr,
            else_expr,
            ..
        } => {
            let then_ty = infer_mono_type(then_expr, symbols, program)?;
            let else_ty = infer_mono_type(else_expr, symbols, program)?;
            join_mono_types(&then_ty, &else_ty)
        }
        HirExpr::Cast { ty, .. } => Some(normalize_mono_type(resolve_type_name(ty, program)?)),
        HirExpr::ToText { .. } => Some(Type::String),
        HirExpr::Index { base, .. } => match infer_mono_type(base, symbols, program)? {
            Type::Array(inner) => Some(*inner),
            _ => None,
        },
        HirExpr::Try { expr, .. } => match infer_mono_type(expr, symbols, program)? {
            Type::Result { ok, .. } => Some(*ok),
            Type::Option(inner) => Some(*inner),
            _ => None,
        },
        HirExpr::StructLit { name, fields, .. } => {
            let template = resolve_type_name(name, program)?;
            let mut bound = HashMap::new();
            if let Type::Struct {
                fields: declared, ..
            } = &template
            {
                for (field, value) in fields {
                    let declared = declared.iter().find(|(n, _)| n == field);
                    if let (Some((_, declared)), Some(got)) =
                        (declared, infer_mono_type(value, symbols, program))
                    {
                        crate::generic::bind(declared, &got, &mut bound);
                    }
                }
            }
            let args = crate::generic::bound_args(&template, &bound);
            Some(crate::generic::instantiate(&template, &args))
        }
        HirExpr::Field { base, field, .. } => {
            let base = match infer_mono_type(base, symbols, program)? {
                // The end of a recursive type's expansion.
                Type::Enum {
                    name,
                    args,
                    variants,
                } if variants.is_empty() => {
                    crate::generic::instantiate(&resolve_type_name(&name, program)?, &args)
                }
                other => other,
            };
            if let Type::Tuple(elems) = &base {
                return flux_hir::tuple_index(field).and_then(|i| elems.get(i).cloned());
            }
            let Type::Struct { fields, .. } = base else {
                return None;
            };
            fields
                .into_iter()
                .find_map(|(name, ty)| (name == *field).then_some(ty))
        }
        HirExpr::Match { arms, .. } => {
            let mut result: Option<Type> = None;
            for arm in arms {
                let ty = infer_mono_type(&arm.expr, symbols, program)?;
                result = Some(match result {
                    Some(found) => join_mono_types(&found, &ty)?,
                    None => ty,
                });
            }
            result
        }
        HirExpr::EnumVariant {
            enum_name,
            variant,
            payload,
            ..
        } => {
            let template = resolve_type_name(enum_name, program)?;
            let mut bound = HashMap::new();
            if let (Type::Enum { variants, .. }, Some(payload)) = (&template, payload.as_deref()) {
                let declared = variants
                    .iter()
                    .find(|(n, _)| n == variant)
                    .and_then(|(_, p)| p.as_ref());
                match (declared, payload) {
                    (
                        Some(Type::Struct {
                            fields: declared, ..
                        }),
                        HirExpr::StructLit { name, fields, .. },
                    ) if name == flux_hir::VARIANT_FIELDS => {
                        for (field, value) in fields {
                            let declared = declared.iter().find(|(n, _)| n == field);
                            if let (Some((_, declared)), Some(got)) =
                                (declared, infer_mono_type(value, symbols, program))
                            {
                                crate::generic::bind(declared, &got, &mut bound);
                            }
                        }
                    }
                    (Some(declared), payload) => {
                        if let Some(got) = infer_mono_type(payload, symbols, program) {
                            crate::generic::bind(declared, &got, &mut bound);
                        }
                    }
                    (None, _) => {}
                }
            }
            let args = crate::generic::bound_args(&template, &bound);
            Some(crate::generic::instantiate(&template, &args))
        }
        HirExpr::Call { callee, args, .. } => {
            if let HirExpr::Field { base, field, .. } = callee.as_ref() {
                let recv = infer_mono_type(base, symbols, program)?;
                if let Some(ty) = user_method_type(&recv, base, field, args, symbols, program) {
                    return Some(ty);
                }
                return library_method_type(&recv, field, args, symbols, program);
            }
            let HirExpr::Ident { symbol, .. } = callee.as_ref() else {
                return None;
            };
            if program.is_event(*symbol) {
                let name = if program.waits_for_text(*symbol, args.len()) {
                    "TextAction"
                } else {
                    "Action"
                };
                return resolve_type_name(&program.web_type(name)?, program);
            }
            let name = program.names.get(symbol).map(String::as_str)?;
            match name {
                // `base with { ... }` has the base's type.
                flux_hir::WITH_FIELDS => infer_mono_type(args.first()?, symbols, program),
                flux_hir::TUPLE_CHECK | flux_hir::GROUPED => {
                    infer_mono_type(args.first()?, symbols, program)
                }
                flux_hir::TUPLE => Some(Type::Tuple(
                    args.iter()
                        .map(|a| infer_mono_type(a, symbols, program))
                        .collect::<Option<Vec<_>>>()?,
                )),
                "Some" => Some(Type::Option(Box::new(infer_mono_type(
                    args.first()?,
                    symbols,
                    program,
                )?))),
                "None" => Some(Type::Option(Box::new(Type::Unit))),
                "Ok" => Some(Type::Result {
                    ok: Box::new(infer_mono_type(args.first()?, symbols, program)?),
                    err: Box::new(Type::String),
                }),
                "Err" => Some(Type::Result {
                    ok: Box::new(Type::Unit),
                    err: Box::new(infer_mono_type(args.first()?, symbols, program)?),
                }),
                "range" => Some(Type::Array(Box::new(Type::Int))),
                "filter" => infer_mono_type(args.first()?, symbols, program),
                "map" | "reduce" => {
                    let cb = args.get(if name == "map" { 1 } else { 2 })?;
                    let Type::Func { ret, .. } = infer_mono_type(cb, symbols, program)? else {
                        return None;
                    };
                    if name == "map" {
                        Some(Type::Array(ret))
                    } else {
                        Some(*ret)
                    }
                }
                _ => program.items.iter().find_map(|item| match item {
                    // A generic function's result for these arguments, so
                    // that `id(id(3))` and `first(twice(3))` infer.
                    HirItem::Fn(function)
                        if function.name == *symbol && !function.type_params.is_empty() =>
                    {
                        generic_call_type(function, args, symbols, program)
                    }
                    HirItem::Fn(function)
                        if function.name == *symbol && function.type_params.is_empty() =>
                    {
                        function
                            .ret
                            .as_ref()
                            .and_then(|ret| hir_type_to_mono_type(ret, program))
                            .or_else(|| body_result_type(function, symbols, program))
                    }
                    _ => None,
                }),
            }
        }
        HirExpr::Closure { fn_symbol, .. } => function_type(fn_symbol, symbols, program),
    }
}

/// The type of two values that must agree: equal ones, or one whose unknown
/// parts the other fixes (`[N, S(1)]`).
fn join_mono_types(a: &Type, b: &Type) -> Option<Type> {
    if a == b {
        return Some(a.clone());
    }
    if !crate::check::mentions_empty(a) && !crate::check::mentions_empty(b) {
        return None;
    }
    crate::check::types_compatible(a, b).then(|| crate::check::refine_unknown(a, b))
}

thread_local! {
    /// The functions whose results are being inferred from their bodies.
    static INFERRING: std::cell::RefCell<Vec<SymbolId>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The type of `function`'s last expression, its result when it declares
/// none. A function that reaches itself while this is inferred has none here
/// (`fn f(self) { self.f() }`).
fn body_result_type(
    function: &HirFn,
    symbols: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) -> Option<Type> {
    if INFERRING.with(|open| open.borrow().contains(&function.name)) {
        return None;
    }
    INFERRING.with(|open| open.borrow_mut().push(function.name));
    let ty = match function.body.stmts.last() {
        Some(HirStmt::Expr(expr)) => infer_mono_type(expr, symbols, program),
        Some(HirStmt::Return(ret)) => ret
            .value
            .as_ref()
            .and_then(|expr| infer_mono_type(expr, symbols, program)),
        _ => None,
    };
    INFERRING.with(|open| open.borrow_mut().pop());
    ty
}

/// The result of `base.method(args)` when `recv`'s type has the method in an
/// impl: a generic impl's for these arguments.
fn user_method_type(
    recv: &Type,
    base: &HirExpr,
    method: &str,
    args: &[HirExpr],
    symbols: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) -> Option<Type> {
    let id = impl_tags(recv)
        .into_iter()
        .find_map(|tag| program.trait_impls.get(&(tag, method.to_string())))?;
    let function = program.items.iter().find_map(|item| match item {
        HirItem::Fn(f) if f.name == *id => Some(f),
        _ => None,
    })?;
    if function.type_params.is_empty() {
        return function
            .ret
            .as_ref()
            .and_then(|ret| hir_type_to_mono_type(ret, program))
            .or_else(|| body_result_type(function, symbols, program));
    }
    let mut all_args = vec![base.clone()];
    all_args.extend(args.iter().cloned());
    generic_call_type(function, &all_args, symbols, program)
}

/// The declared result of a call of the generic `function`, with its type
/// parameters bound from the arguments (callbacks aside).
fn generic_call_type(
    function: &HirFn,
    args: &[HirExpr],
    symbols: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) -> Option<Type> {
    let ret = function.ret.as_ref()?;
    if function.params.len() != args.len() {
        return None;
    }
    let mut substitutions = HashMap::new();
    for (param, arg) in function.params.iter().zip(args) {
        if matches!(arg, HirExpr::Closure { .. }) {
            continue;
        }
        let actual = infer_mono_type(arg, symbols, program)?;
        unify_generic_type(
            &param.ty,
            &actual,
            &function.type_params,
            program,
            &mut substitutions,
        )?;
    }
    if !function
        .type_params
        .iter()
        .all(|p| substitutions.contains_key(p))
    {
        return None;
    }
    let span = function.span;
    let subst: HashMap<&str, HirType> = substitutions
        .iter()
        .map(|(name, ty)| (name.as_str(), type_to_hir_type(ty, span)))
        .collect();
    hir_type_to_mono_type(&substitute_hir_type(ret, &subst), program)
}

/// The result type of the common library methods (`xs.len()`,
/// `s.split(",")`, `o.unwrap_or(0)`), for inferring a generic argument;
/// `None` for anything else, which the type checker then decides.
fn library_method_type(
    recv: &Type,
    method: &str,
    args: &[HirExpr],
    symbols: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) -> Option<Type> {
    let array = |t: Type| Type::Array(Box::new(t));
    // A user's `impl` may give a library type a method of the same name.
    let user_method = program
        .trait_impls
        .iter()
        .any(|((_, name), _)| name == method);
    if user_method {
        return None;
    }
    match (recv, method) {
        (_, "to_string") => Some(Type::String),
        (Type::String | Type::Array(_) | Type::Map { .. }, "len") => Some(Type::Int),
        (Type::String, "split" | "chars" | "lines" | "words") => Some(array(Type::String)),
        (Type::String, "contains" | "starts_with" | "ends_with") => Some(Type::Bool),
        (Type::String, "trim" | "replace" | "to_lower" | "to_upper") => Some(Type::String),
        (Type::String, "split_once") => Some(Type::Option(Box::new(Type::Tuple(vec![
            Type::String,
            Type::String,
        ])))),
        (Type::Array(_), "contains" | "any" | "all") => Some(Type::Bool),
        (Type::Array(_), "sorted" | "sorted_by" | "reversed" | "slice" | "filter") => {
            Some(recv.clone())
        }
        (Type::Array(e), "first" | "last" | "find") => Some(Type::Option(e.clone())),
        (Type::Array(e), "enumerate") => Some(array(Type::Tuple(vec![Type::Int, (**e).clone()]))),
        (Type::Array(_), "join") => Some(Type::String),
        (Type::Array(_), "map") => {
            let Type::Func { ret, .. } = infer_mono_type(args.first()?, symbols, program)? else {
                return None;
            };
            Some(Type::Array(ret))
        }
        (Type::Map { .. }, "has") => Some(Type::Bool),
        (Type::Map { key, .. }, "keys") => Some(array((**key).clone())),
        (Type::Map { value, .. }, "values") => Some(array((**value).clone())),
        (Type::Map { value, .. }, "get_or") => Some((**value).clone()),
        (Type::Map { key, value }, "entries") => {
            Some(array(Type::Tuple(vec![(**key).clone(), (**value).clone()])))
        }
        (Type::Option(t), "unwrap_or") => Some((**t).clone()),
        (Type::Result { ok, .. }, "unwrap_or") => Some((**ok).clone()),
        (Type::Option(_), "is_some" | "is_none") => Some(Type::Bool),
        (Type::Result { .. }, "is_ok" | "is_err") => Some(Type::Bool),
        (t, "abs" | "min" | "max" | "clamp") if t.is_integer() || t.is_float() => Some(t.clone()),
        _ => None,
    }
}

/// The type of the declared function `symbol`, as a value.
pub(crate) fn function_type(
    symbol: &SymbolId,
    symbols: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) -> Option<Type> {
    program.items.iter().find_map(|item| match item {
        HirItem::Fn(function) if function.name == *symbol && function.type_params.is_empty() => {
            let params = function
                .params
                .iter()
                .map(|p| hir_type_to_mono_type(&p.ty, program))
                .collect::<Option<Vec<_>>>()?;
            let ret = match &function.ret {
                Some(ret) => hir_type_to_mono_type(ret, program)?,
                None => match function.body.stmts.last() {
                    Some(HirStmt::Expr(expr)) => {
                        infer_mono_type(expr, symbols, program).or_else(|| {
                            function
                                .params
                                .iter()
                                .any(|p| p.unannotated)
                                .then_some(Type::Empty)
                        })?
                    }
                    _ => Type::Unit,
                },
            };
            Some(Type::Func {
                params,
                ret: Box::new(ret),
            })
        }
        _ => None,
    })
}

fn resolve_type_name(name: &str, program: &HirProgram) -> Option<Type> {
    resolve_named(name, program, &mut Vec::new())
}

fn hir_type_to_mono_type(ty: &HirType, program: &HirProgram) -> Option<Type> {
    hir_to_mono(ty, program, &mut Vec::new())
}

/// `expanding`: the named types being expanded. A recursive reference to one
/// stays a placeholder `Enum { name, variants: [] }`, or this would not end.
fn resolve_named(name: &str, program: &HirProgram, expanding: &mut Vec<String>) -> Option<Type> {
    if let Ok(ty) =
        crate::types::resolve_type_name(name, flux_diagnostics::Span::new(SourceId(0), 0, 0))
    {
        return Some(normalize_mono_type(ty));
    }
    if expanding.iter().any(|open| open == name) {
        return Some(Type::Enum {
            name: name.into(),
            args: vec![],
            variants: vec![],
        });
    }
    expanding.push(name.into());
    let found = program
        .items
        .iter()
        .find_map(|item| match item {
            HirItem::Struct(s) if program.names.get(&s.name).map(String::as_str) == Some(name) => {
                Some(Type::Struct {
                    name: name.into(),
                    args: s.type_params.iter().cloned().map(Type::Var).collect(),
                    fields: s
                        .fields
                        .iter()
                        .filter_map(|(field, ty)| {
                            Some((field.clone(), hir_to_mono(ty, program, expanding)?))
                        })
                        .collect(),
                })
            }
            HirItem::Enum(e) if program.names.get(&e.name).map(String::as_str) == Some(name) => {
                Some(Type::Enum {
                    name: name.into(),
                    args: e.type_params.iter().cloned().map(Type::Var).collect(),
                    variants: e
                        .variants
                        .iter()
                        .map(|(variant, payload)| {
                            (
                                variant.clone(),
                                payload.as_ref().and_then(|payload| match payload {
                                    flux_hir::HirEnumPayload::Tuple(ty) => {
                                        hir_to_mono(ty, program, expanding)
                                    }
                                    flux_hir::HirEnumPayload::Struct(fields) => {
                                        Some(Type::Struct {
                                            name: String::new(),
                                            args: vec![],
                                            fields: fields
                                                .iter()
                                                .filter_map(|(name, ty)| {
                                                    Some((
                                                        name.clone(),
                                                        hir_to_mono(ty, program, expanding)?,
                                                    ))
                                                })
                                                .collect(),
                                        })
                                    }
                                }),
                            )
                        })
                        .collect(),
                })
            }
            _ => None,
        })
        .or_else(|| {
            program
                .type_aliases
                .get(name)
                .and_then(|aliased| hir_to_mono(aliased, program, expanding))
        });
    expanding.pop();
    found
}

fn hir_to_mono(ty: &HirType, program: &HirProgram, expanding: &mut Vec<String>) -> Option<Type> {
    match ty {
        HirType::Named { name, .. } => resolve_named(name, program, expanding),
        // A generic struct's or enum's parameter, in its template.
        HirType::TypeParam { name, .. } => Some(Type::Var(name.clone())),
        HirType::Array { inner, .. } => Some(Type::Array(Box::new(hir_to_mono(
            inner, program, expanding,
        )?))),
        HirType::Option { inner, .. } => Some(Type::Option(Box::new(hir_to_mono(
            inner, program, expanding,
        )?))),
        HirType::Result { ok, err, .. } => Some(Type::Result {
            ok: Box::new(hir_to_mono(ok, program, expanding)?),
            err: Box::new(hir_to_mono(err, program, expanding)?),
        }),
        HirType::Generic { name, args, .. } if name == "Option" && args.len() == 1 => Some(
            Type::Option(Box::new(hir_to_mono(&args[0], program, expanding)?)),
        ),
        HirType::Generic { name, args, .. } if name == "Result" && args.len() == 2 => {
            Some(Type::Result {
                ok: Box::new(hir_to_mono(&args[0], program, expanding)?),
                err: Box::new(hir_to_mono(&args[1], program, expanding)?),
            })
        }
        HirType::Function { params, ret, .. } => Some(Type::Func {
            params: params
                .iter()
                .map(|p| hir_to_mono(p, program, expanding))
                .collect::<Option<Vec<_>>>()?,
            ret: Box::new(match ret {
                Some(ret) => hir_to_mono(ret, program, expanding)?,
                None => Type::Unit,
            }),
        }),
        HirType::Generic { name, args, .. } if name == "Map" && args.len() == 2 => {
            Some(Type::Map {
                key: Box::new(hir_to_mono(&args[0], program, expanding)?),
                value: Box::new(hir_to_mono(&args[1], program, expanding)?),
            })
        }
        HirType::Generic { name, args, .. } if name == flux_hir::TUPLE => Some(Type::Tuple(
            args.iter()
                .map(|a| hir_to_mono(a, program, expanding))
                .collect::<Option<Vec<_>>>()?,
        )),
        HirType::Generic { name, args, .. } => {
            let args = args
                .iter()
                .map(|a| hir_to_mono(a, program, expanding))
                .collect::<Option<Vec<_>>>()?;
            Some(match resolve_named(name, program, expanding)? {
                // A recursive reference: keep its arguments.
                Type::Enum { name, variants, .. } if variants.is_empty() => Type::Enum {
                    name,
                    args,
                    variants,
                },
                template => crate::generic::instantiate(&template, &args),
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn infer_generic_substitutions(
    function: &HirFn,
    type_params: &[String],
    args: &[HirExpr],
    symbols: &HashMap<SymbolId, Type>,
    program: &mut HirProgram,
    source: SourceId,
    diagnostics: &mut DiagnosticBag,
    expected: Option<&Type>,
) -> Option<HashMap<String, Type>> {
    if function.params.len() != args.len() {
        return None;
    }
    let mut substitutions = HashMap::new();
    // Do not let a provisional Int callback parameter constrain a known input.
    for (param, arg) in function.params.iter().zip(args) {
        if !matches!(arg, HirExpr::Closure { .. }) {
            let actual = infer_mono_type(arg, symbols, program)?;
            unify_generic_type(&param.ty, &actual, type_params, program, &mut substitutions)?;
        }
    }
    // What the call's place expects fixes what the arguments leave open
    // (`let xs: [Int] = empty()`); a conflict is the checker's to report.
    if let (Some(expected), Some(ret)) = (expected, function.ret.as_ref()) {
        let mut tried = substitutions.clone();
        if unify_generic_type(ret, expected, type_params, program, &mut tried).is_some() {
            substitutions = tried;
        }
    }
    for (param, arg) in function.params.iter().zip(args) {
        if matches!(arg, HirExpr::Closure { .. }) {
            let partial: HashMap<&str, HirType> = substitutions
                .iter()
                .map(|(name, ty)| (name.as_str(), type_to_hir_type(ty, arg.span())))
                .collect();
            let expected = substitute_hir_type(&param.ty, &partial);
            let actual = crate::check::infer_generic_callback(
                program,
                arg,
                &expected,
                symbols,
                source,
                diagnostics,
            )?;
            unify_generic_type(&param.ty, &actual, type_params, program, &mut substitutions)?;
        }
    }
    type_params
        .iter()
        .all(|p| substitutions.contains_key(p))
        .then_some(substitutions)
}

fn unify_generic_type(
    declared: &HirType,
    actual: &Type,
    type_params: &[String],
    program: &HirProgram,
    substitutions: &mut HashMap<String, Type>,
) -> Option<()> {
    if matches!(actual, Type::Empty) {
        return Some(());
    }
    let parameter_name = match declared {
        HirType::TypeParam { name, .. } => Some(name),
        HirType::Named { name, .. } if type_params.iter().any(|param| param == name) => Some(name),
        _ => None,
    };
    if let Some(name) = parameter_name {
        let actual = normalize_mono_type(actual.clone());
        if let Some(previous) = substitutions.get(name) {
            // Checker types expand nominal fields and use Int64; the mono
            // collector can retain Int aliases and shallower recursive types.
            if !crate::check::types_compatible(previous, &actual) {
                return None;
            }
            // `second(N, S(1))`: a later argument fixes what an earlier one
            // left unknown.
            let refined = crate::check::refine_unknown(previous, &actual);
            substitutions.insert(name.clone(), refined);
            return Some(());
        }
        substitutions.insert(name.clone(), actual);
        return Some(());
    }

    match (declared, actual) {
        (HirType::Array { inner, .. }, Type::Array(actual_inner))
        | (HirType::Option { inner, .. }, Type::Option(actual_inner)) => {
            unify_generic_type(inner, actual_inner, type_params, program, substitutions)
        }
        (
            HirType::Result { ok, err, .. },
            Type::Result {
                ok: actual_ok,
                err: actual_err,
            },
        ) => {
            unify_generic_type(ok, actual_ok, type_params, program, substitutions)?;
            unify_generic_type(err, actual_err, type_params, program, substitutions)
        }
        (
            HirType::Function { params, ret, .. },
            Type::Func {
                params: actual_params,
                ret: actual_ret,
            },
        ) if params.len() == actual_params.len() => {
            for (param, actual) in params.iter().zip(actual_params) {
                unify_generic_type(param, actual, type_params, program, substitutions)?;
            }
            match ret {
                Some(ret) => {
                    unify_generic_type(ret, actual_ret, type_params, program, substitutions)
                }
                None => (**actual_ret == Type::Unit).then_some(()),
            }
        }
        (HirType::Generic { name, args, .. }, Type::Tuple(actual))
            if name == flux_hir::TUPLE && args.len() == actual.len() =>
        {
            for (arg, actual) in args.iter().zip(actual) {
                unify_generic_type(arg, actual, type_params, program, substitutions)?;
            }
            Some(())
        }
        (HirType::Generic { name, args, .. }, Type::Option(actual_inner))
            if name == "Option" && args.len() == 1 =>
        {
            unify_generic_type(&args[0], actual_inner, type_params, program, substitutions)
        }
        (HirType::Generic { name, args, .. }, Type::Result { ok, err })
            if name == "Result" && args.len() == 2 =>
        {
            unify_generic_type(&args[0], ok, type_params, program, substitutions)?;
            unify_generic_type(&args[1], err, type_params, program, substitutions)
        }
        // `Pair[T]` against a `Pair[Int]`.
        (
            HirType::Generic { name, args, .. },
            Type::Struct {
                name: actual_name,
                args: actual_args,
                ..
            }
            | Type::Enum {
                name: actual_name,
                args: actual_args,
                ..
            },
        ) if name == actual_name && args.len() == actual_args.len() => {
            for (arg, actual) in args.iter().zip(actual_args) {
                unify_generic_type(arg, actual, type_params, program, substitutions)?;
            }
            Some(())
        }
        _ => {
            let declared = hir_type_to_mono_type(declared, program)?;
            (normalize_mono_type(declared) == normalize_mono_type(actual.clone())).then_some(())
        }
    }
}

fn remap_instantiated_symbols(
    function: &mut HirFn,
    subst: &HashMap<&str, HirType>,
    program: &mut HirProgram,
    next_id: &mut u32,
) {
    let mut declared = std::collections::HashSet::new();
    for param in &function.params {
        declared.insert(param.name);
    }
    collect_block_local_declarations(&function.body, &mut declared);

    let mut closures = HashMap::new();
    loop {
        let pending: Vec<_> = declared
            .iter()
            .filter_map(|id| {
                if closures.contains_key(id) {
                    return None;
                }
                program.items.iter().find_map(|item| match item {
                    HirItem::Fn(f) if f.name == *id && f.is_closure => Some(f.clone()),
                    _ => None,
                })
            })
            .collect();
        if pending.is_empty() {
            break;
        }
        for f in pending {
            declared.extend(f.params.iter().map(|p| p.name));
            collect_block_local_declarations(&f.body, &mut declared);
            closures.insert(f.name, f);
        }
    }
    let mut remap = HashMap::new();
    let mut declared: Vec<_> = declared.into_iter().collect();
    declared.sort_by_key(|id| id.0);
    for id in declared {
        let Some(symbol) = program.symbols.get(&id).cloned() else {
            continue;
        };
        if !matches!(symbol.kind, SymbolKind::Local { .. } | SymbolKind::Param)
            && !closures.contains_key(&id)
        {
            continue;
        }
        let new_id = SymbolId(*next_id);
        *next_id += 1;
        let name = if closures.contains_key(&id) {
            format!("{}__instance_{}", symbol.name, new_id.0)
        } else {
            symbol.name.clone()
        };
        let new_symbol = Symbol {
            id: new_id,
            name: name.clone(),
            ..symbol.clone()
        };
        program.names.insert(new_id, name);
        program.symbols.insert(new_id, new_symbol);
        remap.insert(id, new_id);
    }
    remap_function_symbols(
        function,
        &Remap {
            symbols: &remap,
            types: subst,
        },
    );
    for (id, template) in closures {
        let mut closure = instantiate_fn(&template, remap[&id], subst);
        closure.ret = None;
        // The template's provisional context is not shared by its instances.
        for p in &mut closure.params {
            if p.unannotated {
                p.ty = HirType::Named {
                    name: "Int".into(),
                    span: p.span,
                };
                p.defaulted_to_int = true;
            }
        }
        remap_function_symbols(
            &mut closure,
            &Remap {
                symbols: &remap,
                types: subst,
            },
        );
        program.items.push(HirItem::Fn(closure));
    }
}

/// What a generic function's instance changes in its copy of the body: fresh
/// symbols for its locals, and concrete types for its type parameters.
struct Remap<'a> {
    symbols: &'a HashMap<SymbolId, SymbolId>,
    types: &'a HashMap<&'a str, HirType>,
}

fn collect_block_local_declarations(
    block: &flux_hir::HirBlock,
    out: &mut std::collections::HashSet<SymbolId>,
) {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Let(binding) => {
                out.insert(binding.name);
                collect_expr_local_declarations(&binding.value, out);
            }
            HirStmt::Assign(assign) => {
                for index in assign.indices() {
                    collect_expr_local_declarations(index, out);
                }
                collect_expr_local_declarations(&assign.value, out);
            }
            HirStmt::Emit(emit) => {
                for arg in &emit.args {
                    collect_expr_local_declarations(arg, out);
                }
            }
            HirStmt::Expr(expr) => collect_expr_local_declarations(expr, out),
            HirStmt::Return(ret) => {
                if let Some(expr) = &ret.value {
                    collect_expr_local_declarations(expr, out);
                }
            }
            HirStmt::If(if_stmt) => {
                collect_if_local_declarations(if_stmt, out);
            }
            HirStmt::While(loop_stmt) => {
                collect_expr_local_declarations(&loop_stmt.cond, out);
                collect_block_local_declarations(&loop_stmt.body, out);
            }
            HirStmt::For(loop_stmt) => {
                out.insert(loop_stmt.name);
                collect_expr_local_declarations(&loop_stmt.iter, out);
                collect_block_local_declarations(&loop_stmt.body, out);
            }
            HirStmt::Watch(watch) => {
                out.extend(watch.prev);
                collect_block_local_declarations(&watch.body, out);
            }
            HirStmt::On(handler) => {
                out.extend(handler.params.iter().copied());
                collect_block_local_declarations(&handler.body, out);
            }
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

fn collect_if_local_declarations(
    if_stmt: &flux_hir::HirIf,
    out: &mut std::collections::HashSet<SymbolId>,
) {
    collect_expr_local_declarations(&if_stmt.cond, out);
    collect_block_local_declarations(&if_stmt.then_branch, out);
    if let Some(else_branch) = &if_stmt.else_branch {
        match else_branch {
            flux_hir::HirElse::If(nested) => collect_if_local_declarations(nested, out),
            flux_hir::HirElse::Block(block) => collect_block_local_declarations(block, out),
        }
    }
}

fn collect_expr_local_declarations(expr: &HirExpr, out: &mut std::collections::HashSet<SymbolId>) {
    match expr {
        HirExpr::Snap { expr, .. }
        | HirExpr::Unary { expr, .. }
        | HirExpr::Cast { expr, .. }
        | HirExpr::ToText { expr, .. }
        | HirExpr::Try { expr, .. } => collect_expr_local_declarations(expr, out),
        HirExpr::Call { callee, args, .. } => {
            collect_expr_local_declarations(callee, out);
            for arg in args {
                collect_expr_local_declarations(arg, out);
            }
        }
        HirExpr::Field { base, .. } => collect_expr_local_declarations(base, out),
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            collect_expr_local_declarations(left, out);
            collect_expr_local_declarations(right, out);
        }
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_expr_local_declarations(cond, out);
            collect_expr_local_declarations(then_expr, out);
            collect_expr_local_declarations(else_expr, out);
        }
        HirExpr::Array { elems, .. } => {
            for elem in elems {
                collect_expr_local_declarations(elem, out);
            }
        }
        HirExpr::StructLit { fields, .. } => {
            for (_, expr) in fields {
                collect_expr_local_declarations(expr, out);
            }
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            collect_expr_local_declarations(scrutinee, out);
            for arm in arms {
                out.extend(arm.bindings.iter().copied());
                if let Some(guard) = &arm.guard {
                    collect_expr_local_declarations(guard, out);
                }
                collect_block_local_declarations(&arm.body, out);
                collect_expr_local_declarations(&arm.expr, out);
            }
        }
        HirExpr::EnumVariant { payload, .. } => {
            if let Some(payload) = payload {
                collect_expr_local_declarations(payload, out);
            }
        }
        HirExpr::Int { .. }
        | HirExpr::Float { .. }
        | HirExpr::Bool { .. }
        | HirExpr::String { .. }
        | HirExpr::Ident { .. } => {}
        HirExpr::Closure { fn_symbol, .. } => {
            out.insert(*fn_symbol);
        }
    }
}

fn remap_function_symbols(function: &mut HirFn, remap: &Remap<'_>) {
    for capture in &mut function.captures {
        remap_id(capture, remap);
    }
    for param in &mut function.params {
        remap_id(&mut param.name, remap);
    }
    remap_block_symbols(&mut function.body, remap);
}

fn remap_id(id: &mut SymbolId, remap: &Remap<'_>) {
    if let Some(mapped) = remap.symbols.get(id) {
        *id = *mapped;
    }
}

fn remap_block_symbols(block: &mut flux_hir::HirBlock, remap: &Remap<'_>) {
    for stmt in &mut block.stmts {
        match stmt {
            HirStmt::Let(binding) => {
                remap_id(&mut binding.name, remap);
                if let Some(ty) = &mut binding.ty {
                    *ty = substitute_hir_type(ty, remap.types);
                }
                remap_expr_symbols(&mut binding.value, remap);
            }
            HirStmt::Assign(assign) => {
                remap_id(&mut assign.name, remap);
                for index in assign.indices_mut() {
                    remap_expr_symbols(index, remap);
                }
                remap_expr_symbols(&mut assign.value, remap);
            }
            HirStmt::Emit(emit) => {
                for arg in &mut emit.args {
                    remap_expr_symbols(arg, remap);
                }
            }
            HirStmt::Expr(expr) => remap_expr_symbols(expr, remap),
            HirStmt::Return(ret) => {
                if let Some(expr) = &mut ret.value {
                    remap_expr_symbols(expr, remap);
                }
            }
            HirStmt::If(if_stmt) => {
                remap_if_symbols(if_stmt, remap);
            }
            HirStmt::While(loop_stmt) => {
                remap_expr_symbols(&mut loop_stmt.cond, remap);
                remap_block_symbols(&mut loop_stmt.body, remap);
            }
            HirStmt::For(loop_stmt) => {
                remap_id(&mut loop_stmt.name, remap);
                remap_expr_symbols(&mut loop_stmt.iter, remap);
                remap_block_symbols(&mut loop_stmt.body, remap);
            }
            HirStmt::Watch(watch) => {
                if let Some(prev) = &mut watch.prev {
                    remap_id(prev, remap);
                }
                remap_block_symbols(&mut watch.body, remap);
            }
            HirStmt::On(handler) => {
                for param in &mut handler.params {
                    remap_id(param, remap);
                }
                remap_block_symbols(&mut handler.body, remap);
            }
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

fn remap_if_symbols(if_stmt: &mut flux_hir::HirIf, remap: &Remap<'_>) {
    remap_expr_symbols(&mut if_stmt.cond, remap);
    remap_block_symbols(&mut if_stmt.then_branch, remap);
    if let Some(else_branch) = &mut if_stmt.else_branch {
        match else_branch {
            flux_hir::HirElse::If(nested) => remap_if_symbols(nested, remap),
            flux_hir::HirElse::Block(block) => remap_block_symbols(block, remap),
        }
    }
}

fn remap_expr_symbols(expr: &mut HirExpr, remap: &Remap<'_>) {
    match expr {
        HirExpr::Ident { symbol, .. } => remap_id(symbol, remap),
        HirExpr::Snap { expr, .. }
        | HirExpr::Unary { expr, .. }
        | HirExpr::Cast { expr, .. }
        | HirExpr::ToText { expr, .. }
        | HirExpr::Try { expr, .. } => remap_expr_symbols(expr, remap),
        HirExpr::Call { callee, args, .. } => {
            remap_expr_symbols(callee, remap);
            for arg in args {
                remap_expr_symbols(arg, remap);
            }
        }
        HirExpr::Field { base, .. } => remap_expr_symbols(base, remap),
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            remap_expr_symbols(left, remap);
            remap_expr_symbols(right, remap);
        }
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            remap_expr_symbols(cond, remap);
            remap_expr_symbols(then_expr, remap);
            remap_expr_symbols(else_expr, remap);
        }
        HirExpr::Array { elems, .. } => {
            for elem in elems {
                remap_expr_symbols(elem, remap);
            }
        }
        HirExpr::StructLit { fields, .. } => {
            for (_, expr) in fields {
                remap_expr_symbols(expr, remap);
            }
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            remap_expr_symbols(scrutinee, remap);
            for arm in arms {
                for binding in &mut arm.bindings {
                    remap_id(binding, remap);
                }
                if let Some(guard) = &mut arm.guard {
                    remap_expr_symbols(guard, remap);
                }
                remap_block_symbols(&mut arm.body, remap);
                remap_expr_symbols(&mut arm.expr, remap);
            }
        }
        HirExpr::EnumVariant { payload, .. } => {
            if let Some(payload) = payload {
                remap_expr_symbols(payload, remap);
            }
        }
        HirExpr::Int { .. }
        | HirExpr::Float { .. }
        | HirExpr::Bool { .. }
        | HirExpr::String { .. } => {}
        // Its body keeps its own symbols; only what it loads here is this function's.
        HirExpr::Closure {
            fn_symbol,
            captures,
            ..
        } => {
            remap_id(fn_symbol, remap);
            for capture in captures {
                remap_id(capture, remap);
            }
        }
    }
}

fn collect_symbol_types(program: &HirProgram) -> HashMap<SymbolId, Type> {
    let mut symbols = HashMap::new();
    for _ in 0..=program.items.len() {
        let before = symbols.len();
        for item in &program.items {
            match item {
                HirItem::Binding(binding) => {
                    collect_expr_symbol_types(&binding.value, &mut symbols, program);
                    let ty = binding
                        .ty
                        .as_ref()
                        .and_then(|ty| hir_type_to_mono_type(ty, program))
                        .or_else(|| infer_mono_type(&binding.value, &symbols, program));
                    if let Some(ty) = ty {
                        symbols.insert(binding.name, ty);
                    }
                }
                HirItem::Fn(function) => {
                    for param in &function.params {
                        if let Some(ty) = hir_type_to_mono_type(&param.ty, program) {
                            symbols.insert(param.name, ty);
                        }
                    }
                    collect_block_symbol_types(&function.body, &mut symbols, program);
                }
                HirItem::Watch(watch) => {
                    collect_block_symbol_types(&watch.body, &mut symbols, program)
                }
                HirItem::On(handler) => {
                    collect_block_symbol_types(&handler.body, &mut symbols, program)
                }
                HirItem::SourceAssign(assign) => {
                    collect_expr_symbol_types(&assign.value, &mut symbols, program)
                }
                HirItem::InitIf(branch) => collect_if_symbol_types(branch, &mut symbols, program),
                HirItem::Impl(implementation) => {
                    for method in &implementation.methods {
                        collect_block_symbol_types(&method.body, &mut symbols, program);
                    }
                }
                HirItem::Struct(_) | HirItem::Enum(_) | HirItem::Trait(_) | HirItem::Event(_) => {}
            }
        }
        if symbols.len() == before {
            break;
        }
    }
    symbols
}

fn collect_if_symbol_types(
    branch: &flux_hir::HirIf,
    symbols: &mut HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    collect_expr_symbol_types(&branch.cond, symbols, program);
    collect_block_symbol_types(&branch.then_branch, symbols, program);
    if let Some(other) = &branch.else_branch {
        match other {
            flux_hir::HirElse::If(nested) => collect_if_symbol_types(nested, symbols, program),
            flux_hir::HirElse::Block(block) => collect_block_symbol_types(block, symbols, program),
        }
    }
}

fn collect_block_symbol_types(
    block: &flux_hir::HirBlock,
    symbols: &mut HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Let(binding) => {
                collect_expr_symbol_types(&binding.value, symbols, program);
                if let Some(ty) = binding
                    .ty
                    .as_ref()
                    .and_then(|ty| hir_type_to_mono_type(ty, program))
                    .or_else(|| infer_mono_type(&binding.value, symbols, program))
                {
                    symbols.insert(binding.name, ty);
                }
            }
            HirStmt::Assign(assign) => {
                for index in assign.indices() {
                    collect_expr_symbol_types(index, symbols, program);
                }
                collect_expr_symbol_types(&assign.value, symbols, program);
            }
            HirStmt::Expr(expr) => collect_expr_symbol_types(expr, symbols, program),
            HirStmt::Emit(emit) => {
                for arg in &emit.args {
                    collect_expr_symbol_types(arg, symbols, program);
                }
            }
            HirStmt::Return(ret) => {
                if let Some(expr) = &ret.value {
                    collect_expr_symbol_types(expr, symbols, program);
                }
            }
            HirStmt::If(branch) => collect_if_symbol_types(branch, symbols, program),
            HirStmt::While(loop_stmt) => {
                collect_expr_symbol_types(&loop_stmt.cond, symbols, program);
                collect_block_symbol_types(&loop_stmt.body, symbols, program);
            }
            HirStmt::For(loop_stmt) => {
                collect_expr_symbol_types(&loop_stmt.iter, symbols, program);
                match infer_mono_type(&loop_stmt.iter, symbols, program) {
                    Some(Type::Array(inner)) => {
                        symbols.insert(loop_stmt.name, *inner);
                    }
                    // A map gives `(key, value)` tuples.
                    Some(Type::Map { key, value }) => {
                        symbols.insert(loop_stmt.name, Type::Tuple(vec![*key, *value]));
                    }
                    _ => {}
                }
                collect_block_symbol_types(&loop_stmt.body, symbols, program);
            }
            HirStmt::Watch(watch) => collect_block_symbol_types(&watch.body, symbols, program),
            HirStmt::On(handler) => collect_block_symbol_types(&handler.body, symbols, program),
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

/// Symbols are unique across scopes, so arm locals can share this type map.
fn collect_expr_symbol_types(
    expr: &HirExpr,
    symbols: &mut HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    match expr {
        HirExpr::Snap { expr, .. }
        | HirExpr::Unary { expr, .. }
        | HirExpr::Cast { expr, .. }
        | HirExpr::ToText { expr, .. }
        | HirExpr::Try { expr, .. } => collect_expr_symbol_types(expr, symbols, program),
        HirExpr::Call { callee, args, .. } => {
            collect_expr_symbol_types(callee, symbols, program);
            for arg in args {
                collect_expr_symbol_types(arg, symbols, program);
            }
        }
        HirExpr::Field { base, .. } => collect_expr_symbol_types(base, symbols, program),
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            collect_expr_symbol_types(left, symbols, program);
            collect_expr_symbol_types(right, symbols, program);
        }
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_expr_symbol_types(cond, symbols, program);
            collect_expr_symbol_types(then_expr, symbols, program);
            collect_expr_symbol_types(else_expr, symbols, program);
        }
        HirExpr::Array { elems, .. } => {
            for elem in elems {
                collect_expr_symbol_types(elem, symbols, program);
            }
        }
        HirExpr::StructLit { fields, .. } => {
            for (_, value) in fields {
                collect_expr_symbol_types(value, symbols, program);
            }
        }
        HirExpr::EnumVariant { payload, .. } => {
            if let Some(payload) = payload {
                collect_expr_symbol_types(payload, symbols, program);
            }
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            collect_expr_symbol_types(scrutinee, symbols, program);
            let scrutinee_type = infer_mono_type(scrutinee, symbols, program);
            for arm in arms {
                if let Some(ty) = &scrutinee_type {
                    collect_pattern_symbol_types(arm, ty, symbols, program);
                }
                if let Some(literal) = &arm.literal {
                    collect_expr_symbol_types(literal, symbols, program);
                }
                if let Some(guard) = &arm.guard {
                    collect_expr_symbol_types(guard, symbols, program);
                }
                collect_block_symbol_types(&arm.body, symbols, program);
                collect_expr_symbol_types(&arm.expr, symbols, program);
            }
        }
        // Closure bodies are separate function items.
        HirExpr::Int { .. }
        | HirExpr::Float { .. }
        | HirExpr::Bool { .. }
        | HirExpr::String { .. }
        | HirExpr::Ident { .. }
        | HirExpr::Closure { .. } => {}
    }
}

fn collect_pattern_symbol_types(
    arm: &flux_hir::HirMatchArm,
    scrutinee: &Type,
    symbols: &mut HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    if arm.bindings.is_empty() {
        return;
    }
    let payload = match scrutinee {
        _ if arm.variant.is_empty() => Some(scrutinee.clone()),
        Type::Option(inner) if arm.variant == "Some" => Some((**inner).clone()),
        Type::Result { ok, .. } if arm.variant == "Ok" => Some((**ok).clone()),
        Type::Result { err, .. } if arm.variant == "Err" => Some((**err).clone()),
        Type::Enum {
            name,
            args,
            variants,
        } => {
            // Resolve the named boundary of a recursive enum when needed.
            let expanded;
            let variants = if variants.is_empty() {
                expanded =
                    resolve_type_name(name, program).map(|t| crate::generic::instantiate(&t, args));
                match &expanded {
                    Some(Type::Enum { variants, .. }) => variants,
                    _ => return,
                }
            } else {
                variants
            };
            variants
                .iter()
                .find(|(name, _)| name == &arm.variant)
                .and_then(|(_, payload)| payload.clone())
        }
        _ => None,
    };
    let Some(payload) = payload else { return };
    if arm.binding_fields.is_empty() {
        if let Some(binding) = arm.bindings.first() {
            symbols.insert(*binding, payload);
        }
    } else if let Type::Struct { fields, .. } = payload {
        for (binding, field) in arm.bindings.iter().zip(&arm.binding_fields) {
            if let Some((_, ty)) = fields.iter().find(|(name, _)| name == field) {
                symbols.insert(*binding, ty.clone());
            }
        }
    }
}

fn substitute_hir_type(ty: &HirType, subst: &HashMap<&str, HirType>) -> HirType {
    match ty {
        HirType::TypeParam { name, span } => {
            subst
                .get(name.as_str())
                .cloned()
                .unwrap_or(HirType::TypeParam {
                    name: name.clone(),
                    span: *span,
                })
        }
        HirType::Named { name, span } if subst.contains_key(name.as_str()) => {
            subst.get(name.as_str()).cloned().unwrap()
        }
        HirType::Array { inner, span } => HirType::Array {
            inner: Box::new(substitute_hir_type(inner, subst)),
            span: *span,
        },
        HirType::Option { inner, span } => HirType::Option {
            inner: Box::new(substitute_hir_type(inner, subst)),
            span: *span,
        },
        HirType::Result { ok, err, span } => HirType::Result {
            ok: Box::new(substitute_hir_type(ok, subst)),
            err: Box::new(substitute_hir_type(err, subst)),
            span: *span,
        },
        HirType::Generic { name, args, span } => HirType::Generic {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_hir_type(arg, subst))
                .collect(),
            span: *span,
        },
        HirType::Function { params, ret, span } => HirType::Function {
            params: params
                .iter()
                .map(|p| substitute_hir_type(p, subst))
                .collect(),
            ret: ret
                .as_ref()
                .map(|r| Box::new(substitute_hir_type(r, subst))),
            span: *span,
        },
        other => other.clone(),
    }
}

fn instantiate_fn(template: &HirFn, name: SymbolId, subst: &HashMap<&str, HirType>) -> HirFn {
    HirFn {
        act: template.act,
        is_closure: template.is_closure,
        name,
        type_params: vec![],
        params: template
            .params
            .iter()
            .map(|p| HirParam {
                name: p.name,
                ty: substitute_hir_type(&p.ty, subst),
                unannotated: p.unannotated,
                defaulted_to_int: p.defaulted_to_int,
                span: p.span,
            })
            .collect(),
        captures: template.captures.clone(),
        ret: template.ret.as_ref().map(|t| substitute_hir_type(t, subst)),
        body: template.body.clone(),
        reactive: template.reactive,
        span: template.span,
    }
}

fn collect_generic_calls(
    program: &HirProgram,
    generic_fns: &HashMap<String, flux_hir::GenericFnTemplate>,
    out: &mut std::collections::HashSet<String>,
) {
    for item in &program.items {
        walk_item_calls(item, program, generic_fns, out);
    }
}

fn walk_item_calls(
    item: &HirItem,
    program: &HirProgram,
    generic_fns: &HashMap<String, flux_hir::GenericFnTemplate>,
    out: &mut std::collections::HashSet<String>,
) {
    match item {
        HirItem::Binding(b) => walk_expr_calls(&b.value, program, generic_fns, out),
        HirItem::Fn(f) => walk_block_calls(&f.body, program, generic_fns, out),
        HirItem::Watch(w) => walk_block_calls(&w.body, program, generic_fns, out),
        HirItem::On(o) => walk_block_calls(&o.body, program, generic_fns, out),
        HirItem::SourceAssign(a) => walk_expr_calls(&a.value, program, generic_fns, out),
        HirItem::InitIf(i) => walk_if_calls(i, program, generic_fns, out),
        _ => {}
    }
}

fn walk_if_calls(
    i: &flux_hir::HirIf,
    program: &HirProgram,
    generic_fns: &HashMap<String, flux_hir::GenericFnTemplate>,
    out: &mut std::collections::HashSet<String>,
) {
    walk_expr_calls(&i.cond, program, generic_fns, out);
    walk_block_calls(&i.then_branch, program, generic_fns, out);
    if let Some(e) = &i.else_branch {
        match e {
            flux_hir::HirElse::If(inner) => walk_if_calls(inner, program, generic_fns, out),
            flux_hir::HirElse::Block(b) => walk_block_calls(b, program, generic_fns, out),
        }
    }
}

fn walk_block_calls(
    block: &flux_hir::HirBlock,
    program: &HirProgram,
    generic_fns: &HashMap<String, flux_hir::GenericFnTemplate>,
    out: &mut std::collections::HashSet<String>,
) {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Expr(e) => walk_expr_calls(e, program, generic_fns, out),
            HirStmt::Let(s) => walk_expr_calls(&s.value, program, generic_fns, out),
            HirStmt::Assign(a) => {
                for index in a.indices() {
                    walk_expr_calls(index, program, generic_fns, out);
                }
                walk_expr_calls(&a.value, program, generic_fns, out);
            }
            HirStmt::Return(r) => {
                if let Some(v) = &r.value {
                    walk_expr_calls(v, program, generic_fns, out);
                }
            }
            HirStmt::If(i) => walk_if_calls(i, program, generic_fns, out),
            HirStmt::While(w) => {
                walk_expr_calls(&w.cond, program, generic_fns, out);
                walk_block_calls(&w.body, program, generic_fns, out);
            }
            HirStmt::For(f) => {
                walk_expr_calls(&f.iter, program, generic_fns, out);
                walk_block_calls(&f.body, program, generic_fns, out);
            }
            HirStmt::Watch(w) => walk_block_calls(&w.body, program, generic_fns, out),
            HirStmt::On(o) => walk_block_calls(&o.body, program, generic_fns, out),
            HirStmt::Emit(e) => {
                for arg in &e.args {
                    walk_expr_calls(arg, program, generic_fns, out);
                }
            }
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

fn walk_expr_calls(
    expr: &HirExpr,
    program: &HirProgram,
    generic_fns: &HashMap<String, flux_hir::GenericFnTemplate>,
    out: &mut std::collections::HashSet<String>,
) {
    if let HirExpr::Call { callee, .. } = expr {
        if let HirExpr::Ident { symbol, .. } = callee.as_ref() {
            if let Some(name) = program.names.get(symbol) {
                if generic_fns.contains_key(name) {
                    out.insert(name.clone());
                }
            }
        }
    }
    match expr {
        HirExpr::Call { callee, args, .. } => {
            walk_expr_calls(callee, program, generic_fns, out);
            for a in args {
                walk_expr_calls(a, program, generic_fns, out);
            }
        }
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            walk_expr_calls(left, program, generic_fns, out);
            walk_expr_calls(right, program, generic_fns, out);
        }
        HirExpr::Unary { expr, .. } => walk_expr_calls(expr, program, generic_fns, out),
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            walk_expr_calls(cond, program, generic_fns, out);
            walk_expr_calls(then_expr, program, generic_fns, out);
            walk_expr_calls(else_expr, program, generic_fns, out);
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            walk_expr_calls(scrutinee, program, generic_fns, out);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    walk_expr_calls(guard, program, generic_fns, out);
                }
                walk_block_calls(&arm.body, program, generic_fns, out);
                walk_expr_calls(&arm.expr, program, generic_fns, out);
            }
        }
        HirExpr::Field { base, .. } => walk_expr_calls(base, program, generic_fns, out),
        HirExpr::Snap { expr: inner, .. }
        | HirExpr::Cast { expr: inner, .. }
        | HirExpr::ToText { expr: inner, .. }
        | HirExpr::Try { expr: inner, .. } => {
            walk_expr_calls(inner, program, generic_fns, out);
        }
        HirExpr::Array { elems, .. } => {
            for e in elems {
                walk_expr_calls(e, program, generic_fns, out);
            }
        }
        HirExpr::StructLit { fields, .. } => {
            for (_, e) in fields {
                walk_expr_calls(e, program, generic_fns, out);
            }
        }
        HirExpr::EnumVariant {
            payload: Some(p), ..
        } => {
            walk_expr_calls(p, program, generic_fns, out);
        }
        _ => {}
    }
}

fn collect_all_call_sites(
    program: &HirProgram,
    base_name: &str,
) -> Vec<(Vec<HirExpr>, flux_diagnostics::Span)> {
    let mut out = Vec::new();
    for item in &program.items {
        collect_calls_in_item(program, item, base_name, &mut out);
    }
    out
}

fn collect_calls_in_item(
    program: &HirProgram,
    item: &HirItem,
    base_name: &str,
    out: &mut Vec<(Vec<HirExpr>, flux_diagnostics::Span)>,
) {
    match item {
        HirItem::Binding(b) => collect_calls_in_expr(program, &b.value, base_name, out),
        HirItem::Fn(f) if !f.type_params.is_empty() => {}
        HirItem::Fn(f) => collect_calls_in_block(program, &f.body, base_name, out),
        HirItem::Watch(w) => collect_calls_in_block(program, &w.body, base_name, out),
        HirItem::On(o) => collect_calls_in_block(program, &o.body, base_name, out),
        HirItem::SourceAssign(a) => collect_calls_in_expr(program, &a.value, base_name, out),
        HirItem::InitIf(i) => collect_calls_in_if(program, i, base_name, out),
        _ => {}
    }
}

fn collect_calls_in_if(
    program: &HirProgram,
    branch: &flux_hir::HirIf,
    base_name: &str,
    out: &mut Vec<(Vec<HirExpr>, flux_diagnostics::Span)>,
) {
    collect_calls_in_expr(program, &branch.cond, base_name, out);
    collect_calls_in_block(program, &branch.then_branch, base_name, out);
    if let Some(other) = &branch.else_branch {
        match other {
            flux_hir::HirElse::If(nested) => collect_calls_in_if(program, nested, base_name, out),
            flux_hir::HirElse::Block(block) => {
                collect_calls_in_block(program, block, base_name, out)
            }
        }
    }
}

fn collect_calls_in_block(
    program: &HirProgram,
    block: &flux_hir::HirBlock,
    base_name: &str,
    out: &mut Vec<(Vec<HirExpr>, flux_diagnostics::Span)>,
) {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Expr(e) => collect_calls_in_expr(program, e, base_name, out),
            HirStmt::Let(s) => collect_calls_in_expr(program, &s.value, base_name, out),
            HirStmt::Assign(a) => {
                for index in a.indices() {
                    collect_calls_in_expr(program, index, base_name, out);
                }
                collect_calls_in_expr(program, &a.value, base_name, out);
            }
            HirStmt::Return(r) => {
                if let Some(v) = &r.value {
                    collect_calls_in_expr(program, v, base_name, out);
                }
            }
            HirStmt::If(i) => collect_calls_in_if(program, i, base_name, out),
            HirStmt::While(w) => {
                collect_calls_in_expr(program, &w.cond, base_name, out);
                collect_calls_in_block(program, &w.body, base_name, out);
            }
            HirStmt::For(f) => {
                collect_calls_in_expr(program, &f.iter, base_name, out);
                collect_calls_in_block(program, &f.body, base_name, out);
            }
            HirStmt::Watch(w) => collect_calls_in_block(program, &w.body, base_name, out),
            HirStmt::On(o) => collect_calls_in_block(program, &o.body, base_name, out),
            HirStmt::Emit(e) => {
                for arg in &e.args {
                    collect_calls_in_expr(program, arg, base_name, out);
                }
            }
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

fn collect_calls_in_expr(
    program: &HirProgram,
    expr: &HirExpr,
    base_name: &str,
    out: &mut Vec<(Vec<HirExpr>, flux_diagnostics::Span)>,
) {
    if let HirExpr::Call { callee, args, span } = expr {
        if let HirExpr::Ident { symbol, .. } = callee.as_ref() {
            if program.names.get(symbol).map(|n| n.as_str()) == Some(base_name) {
                out.push((args.clone(), *span));
            }
        }
    }
    match expr {
        HirExpr::Call { callee, args, .. } => {
            collect_calls_in_expr(program, callee, base_name, out);
            for a in args {
                collect_calls_in_expr(program, a, base_name, out);
            }
        }
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            collect_calls_in_expr(program, left, base_name, out);
            collect_calls_in_expr(program, right, base_name, out);
        }
        HirExpr::Unary { expr, .. } => collect_calls_in_expr(program, expr, base_name, out),
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_calls_in_expr(program, cond, base_name, out);
            collect_calls_in_expr(program, then_expr, base_name, out);
            collect_calls_in_expr(program, else_expr, base_name, out);
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            collect_calls_in_expr(program, scrutinee, base_name, out);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    collect_calls_in_expr(program, guard, base_name, out);
                }
                collect_calls_in_block(program, &arm.body, base_name, out);
                collect_calls_in_expr(program, &arm.expr, base_name, out);
            }
        }
        HirExpr::Field { base, .. } => collect_calls_in_expr(program, base, base_name, out),
        HirExpr::Snap { expr: inner, .. }
        | HirExpr::Cast { expr: inner, .. }
        | HirExpr::ToText { expr: inner, .. }
        | HirExpr::Try { expr: inner, .. } => {
            collect_calls_in_expr(program, inner, base_name, out);
        }
        HirExpr::Array { elems, .. } => {
            for e in elems {
                collect_calls_in_expr(program, e, base_name, out);
            }
        }
        HirExpr::StructLit { fields, .. } => {
            for (_, e) in fields {
                collect_calls_in_expr(program, e, base_name, out);
            }
        }
        HirExpr::EnumVariant {
            payload: Some(p), ..
        } => {
            collect_calls_in_expr(program, p, base_name, out);
        }
        _ => {}
    }
}

fn call_matches_types(
    args: &[HirExpr],
    expected: &[Type],
    symbols: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) -> bool {
    if args.len() != expected.len() {
        return false;
    }
    args.iter()
        .zip(expected.iter())
        .all(|(arg, ty)| infer_mono_type(arg, symbols, program).as_ref() == Some(ty))
}

thread_local! {
    /// The call a specialization is for: its arguments' types alone do not
    /// tell calls apart whose expected types differ (`empty()` as `[Int]`
    /// here and `[String]` there).
    static REWRITE_AT: std::cell::Cell<Option<flux_diagnostics::Span>> =
        const { std::cell::Cell::new(None) };
}

fn rewrite_matching_calls(
    program: &mut HirProgram,
    from: &str,
    to: &str,
    match_types: &[Type],
    symbol_types: &HashMap<SymbolId, Type>,
) {
    let to_id = program
        .names
        .iter()
        .find(|(_, n)| n.as_str() == to)
        .map(|(id, _)| *id);
    let Some(to_id) = to_id else { return };
    let from_id = program
        .names
        .iter()
        .find(|(_, n)| n.as_str() == from)
        .map(|(id, _)| *id);
    let Some(from_id) = from_id else { return };

    let type_context = program.clone();
    for item in &mut program.items {
        rewrite_item_matching_calls(
            item,
            from_id,
            to_id,
            match_types,
            symbol_types,
            &type_context,
        );
    }
}

fn rewrite_item_matching_calls(
    item: &mut HirItem,
    from: SymbolId,
    to: SymbolId,
    match_types: &[Type],
    symbol_types: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    match item {
        HirItem::Binding(b) => {
            rewrite_expr_matching_calls(&mut b.value, from, to, match_types, symbol_types, program)
        }
        HirItem::Fn(f) => {
            rewrite_block_matching_calls(&mut f.body, from, to, match_types, symbol_types, program)
        }
        HirItem::Watch(w) => {
            rewrite_block_matching_calls(&mut w.body, from, to, match_types, symbol_types, program)
        }
        HirItem::On(o) => {
            rewrite_block_matching_calls(&mut o.body, from, to, match_types, symbol_types, program)
        }
        HirItem::SourceAssign(a) => {
            rewrite_expr_matching_calls(&mut a.value, from, to, match_types, symbol_types, program)
        }
        HirItem::InitIf(i) => {
            rewrite_if_matching_calls(i, from, to, match_types, symbol_types, program)
        }
        _ => {}
    }
}

fn rewrite_if_matching_calls(
    branch: &mut flux_hir::HirIf,
    from: SymbolId,
    to: SymbolId,
    match_types: &[Type],
    symbol_types: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    rewrite_expr_matching_calls(
        &mut branch.cond,
        from,
        to,
        match_types,
        symbol_types,
        program,
    );
    rewrite_block_matching_calls(
        &mut branch.then_branch,
        from,
        to,
        match_types,
        symbol_types,
        program,
    );
    if let Some(other) = &mut branch.else_branch {
        match other {
            flux_hir::HirElse::If(nested) => {
                rewrite_if_matching_calls(nested, from, to, match_types, symbol_types, program)
            }
            flux_hir::HirElse::Block(block) => {
                rewrite_block_matching_calls(block, from, to, match_types, symbol_types, program)
            }
        }
    }
}

fn rewrite_block_matching_calls(
    block: &mut flux_hir::HirBlock,
    from: SymbolId,
    to: SymbolId,
    match_types: &[Type],
    symbol_types: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    for stmt in &mut block.stmts {
        match stmt {
            HirStmt::Expr(e) => {
                rewrite_expr_matching_calls(e, from, to, match_types, symbol_types, program)
            }
            HirStmt::Let(s) => rewrite_expr_matching_calls(
                &mut s.value,
                from,
                to,
                match_types,
                symbol_types,
                program,
            ),
            HirStmt::Assign(a) => {
                for index in a.indices_mut() {
                    rewrite_expr_matching_calls(
                        index,
                        from,
                        to,
                        match_types,
                        symbol_types,
                        program,
                    );
                }
                rewrite_expr_matching_calls(
                    &mut a.value,
                    from,
                    to,
                    match_types,
                    symbol_types,
                    program,
                );
            }
            HirStmt::Return(r) => {
                if let Some(v) = &mut r.value {
                    rewrite_expr_matching_calls(v, from, to, match_types, symbol_types, program);
                }
            }
            HirStmt::If(i) => {
                rewrite_if_matching_calls(i, from, to, match_types, symbol_types, program)
            }
            HirStmt::While(w) => {
                rewrite_expr_matching_calls(
                    &mut w.cond,
                    from,
                    to,
                    match_types,
                    symbol_types,
                    program,
                );
                rewrite_block_matching_calls(
                    &mut w.body,
                    from,
                    to,
                    match_types,
                    symbol_types,
                    program,
                );
            }
            HirStmt::For(f) => {
                rewrite_expr_matching_calls(
                    &mut f.iter,
                    from,
                    to,
                    match_types,
                    symbol_types,
                    program,
                );
                rewrite_block_matching_calls(
                    &mut f.body,
                    from,
                    to,
                    match_types,
                    symbol_types,
                    program,
                );
            }
            HirStmt::Watch(w) => rewrite_block_matching_calls(
                &mut w.body,
                from,
                to,
                match_types,
                symbol_types,
                program,
            ),
            HirStmt::On(o) => rewrite_block_matching_calls(
                &mut o.body,
                from,
                to,
                match_types,
                symbol_types,
                program,
            ),
            HirStmt::Emit(e) => {
                for arg in &mut e.args {
                    rewrite_expr_matching_calls(arg, from, to, match_types, symbol_types, program);
                }
            }
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
        }
    }
}

fn rewrite_expr_matching_calls(
    expr: &mut HirExpr,
    from: SymbolId,
    to: SymbolId,
    match_types: &[Type],
    symbol_types: &HashMap<SymbolId, Type>,
    program: &HirProgram,
) {
    if let HirExpr::Call { callee, args, span } = expr {
        let here = REWRITE_AT.with(|at| at.get().is_none_or(|at| at == *span));
        if let HirExpr::Ident { symbol, .. } = callee.as_mut() {
            if *symbol == from
                && here
                && call_matches_types(args, match_types, symbol_types, program)
            {
                *symbol = to;
            }
        }
    }
    match expr {
        HirExpr::Call { callee, args, .. } => {
            rewrite_expr_matching_calls(callee, from, to, match_types, symbol_types, program);
            for a in args {
                rewrite_expr_matching_calls(a, from, to, match_types, symbol_types, program);
            }
        }
        HirExpr::Binary { left, right, .. }
        | HirExpr::Index {
            base: left,
            index: right,
            ..
        } => {
            rewrite_expr_matching_calls(left, from, to, match_types, symbol_types, program);
            rewrite_expr_matching_calls(right, from, to, match_types, symbol_types, program);
        }
        HirExpr::Unary { expr: inner, .. } => {
            rewrite_expr_matching_calls(inner, from, to, match_types, symbol_types, program)
        }
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            rewrite_expr_matching_calls(cond, from, to, match_types, symbol_types, program);
            rewrite_expr_matching_calls(then_expr, from, to, match_types, symbol_types, program);
            rewrite_expr_matching_calls(else_expr, from, to, match_types, symbol_types, program);
        }
        HirExpr::Match {
            scrutinee, arms, ..
        } => {
            rewrite_expr_matching_calls(scrutinee, from, to, match_types, symbol_types, program);
            for arm in arms {
                if let Some(guard) = &mut arm.guard {
                    rewrite_expr_matching_calls(
                        guard,
                        from,
                        to,
                        match_types,
                        symbol_types,
                        program,
                    );
                }
                rewrite_block_matching_calls(
                    &mut arm.body,
                    from,
                    to,
                    match_types,
                    symbol_types,
                    program,
                );
                rewrite_expr_matching_calls(
                    &mut arm.expr,
                    from,
                    to,
                    match_types,
                    symbol_types,
                    program,
                );
            }
        }
        HirExpr::Field { base, .. } => {
            rewrite_expr_matching_calls(base, from, to, match_types, symbol_types, program)
        }
        HirExpr::Snap { expr: inner, .. }
        | HirExpr::Cast { expr: inner, .. }
        | HirExpr::ToText { expr: inner, .. }
        | HirExpr::Try { expr: inner, .. } => {
            rewrite_expr_matching_calls(inner, from, to, match_types, symbol_types, program);
        }
        HirExpr::Array { elems, .. } => {
            for e in elems {
                rewrite_expr_matching_calls(e, from, to, match_types, symbol_types, program);
            }
        }
        HirExpr::StructLit { fields, .. } => {
            for (_, e) in fields {
                rewrite_expr_matching_calls(e, from, to, match_types, symbol_types, program);
            }
        }
        HirExpr::EnumVariant {
            payload: Some(p), ..
        } => {
            rewrite_expr_matching_calls(p, from, to, match_types, symbol_types, program);
        }
        _ => {}
    }
}
