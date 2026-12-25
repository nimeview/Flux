//! Expression → stack-machine bytecode ([`Inst`]) generation.

use flux_hir::{HirExpr, HirMatchArm, HirProgram, HirStmt, SymbolKind};
use flux_syntax::BinaryOp;

use crate::{Inst, IrValue};

use super::runtime_symbol_name;

pub(super) fn lower_expr(expr: &HirExpr, program: &HirProgram) -> Vec<Inst> {
    let mut code = Vec::new();
    emit_expr(expr, program, &mut code);
    code
}

/// A block arm runs inside expression code: `let` and local assignment bind
/// with `BindLocal`; an expression statement's value is bound to a NUL-named
/// scratch local (no user name can collide) and dropped.
fn emit_arm_body(arm: &HirMatchArm, program: &HirProgram, code: &mut Vec<Inst>) {
    for stmt in &arm.body.stmts {
        let (value, target) = match stmt {
            HirStmt::Let(l) => (&l.value, runtime_symbol_name(program, &l.name)),
            HirStmt::Assign(a) => (&a.value, runtime_symbol_name(program, &a.name)),
            HirStmt::Expr(e) => (e, Some("\0flux_discard".to_string())),
            _ => continue,
        };
        emit_expr(value, program, code);
        code.push(Inst::BindLocal {
            name: target.unwrap_or_else(|| "\0flux_discard".to_string()),
            slot: 0,
        });
    }
}

fn emit_match_bindings(
    scrutinee_name: &str,
    arm: &HirMatchArm,
    program: &HirProgram,
    code: &mut Vec<Inst>,
) {
    if arm.bindings.is_empty() {
        return;
    }
    if !arm.variant.is_empty() && arm.binding_fields.is_empty() {
        code.push(Inst::Load(scrutinee_name.to_string()));
        code.push(Inst::VariantPayloadGet { field: None });
        if let Some(sym) = arm.bindings.first() {
            if let Some(name) = runtime_symbol_name(program, sym) {
                code.push(Inst::BindLocal { name, slot: 0 });
            }
        }
    } else if arm.variant.is_empty() && arm.bindings.len() == 1 {
        code.push(Inst::Load(scrutinee_name.to_string()));
        if let Some(name) = runtime_symbol_name(program, &arm.bindings[0]) {
            code.push(Inst::BindLocal { name, slot: 0 });
        }
    } else if !arm.binding_fields.is_empty() {
        for (sym, field) in arm.bindings.iter().zip(arm.binding_fields.iter()) {
            code.push(Inst::Load(scrutinee_name.to_string()));
            code.push(Inst::VariantPayloadGet {
                field: Some(field.clone()),
            });
            if let Some(name) = runtime_symbol_name(program, sym) {
                code.push(Inst::BindLocal { name, slot: 0 });
            }
        }
    }
}

fn emit_match_arm_cond(
    scrutinee_name: &str,
    arm: &HirMatchArm,
    program: &HirProgram,
    code: &mut Vec<Inst>,
) {
    if let Some(literal) = &arm.literal {
        code.push(Inst::Load(scrutinee_name.to_string()));
        emit_expr(literal, program, code);
        code.push(Inst::CmpEq);
        if let Some(guard) = &arm.guard {
            let mut guard_code = Vec::new();
            emit_expr(guard, program, &mut guard_code);
            code.push(Inst::ShortAnd(guard_code));
        }
        return;
    }
    if arm.variant.is_empty() {
        if let Some(guard) = &arm.guard {
            emit_match_bindings(scrutinee_name, arm, program, code);
            emit_expr(guard, program, code);
        } else {
            code.push(Inst::Const(IrValue::Bool(true)));
        }
        return;
    }
    code.push(Inst::Load(scrutinee_name.to_string()));
    code.push(Inst::VariantTagEq(arm.variant.clone()));
    if arm.guard.is_some() {
        let mut guard_code = Vec::new();
        emit_match_bindings(scrutinee_name, arm, program, &mut guard_code);
        if let Some(guard) = &arm.guard {
            emit_expr(guard, program, &mut guard_code);
        }
        code.push(Inst::ShortAnd(guard_code));
    }
}

/// Best-effort receiver type tag for trait method dispatch (e.g. `(42).to_string()`),
/// derived structurally without a full type checker. Returns `None` when the
/// expression's type can't be determined this way (e.g. identifiers, calls).
#[allow(clippy::only_used_in_recursion)]
fn static_type_tag(expr: &HirExpr, program: &HirProgram) -> Option<String> {
    match expr {
        HirExpr::Int { .. } => Some("Int".to_string()),
        HirExpr::Float { .. } => Some("Float".to_string()),
        HirExpr::Bool { .. } => Some("Bool".to_string()),
        HirExpr::String { .. } => Some("String".to_string()),
        HirExpr::StructLit { name, .. } => Some(name.clone()),
        HirExpr::EnumVariant { enum_name, .. } => Some(enum_name.clone()),
        HirExpr::Snap { expr, .. } => static_type_tag(expr, program),
        _ => None,
    }
}

fn emit_expr(expr: &HirExpr, program: &HirProgram, code: &mut Vec<Inst>) {
    match expr {
        HirExpr::Int { value, .. } => code.push(Inst::Const(IrValue::Int(*value))),
        HirExpr::Float { value, .. } => code.push(Inst::Const(IrValue::Float(*value))),
        HirExpr::Bool { value, .. } => code.push(Inst::Const(IrValue::Bool(*value))),
        HirExpr::String { value, .. } => code.push(Inst::Const(IrValue::String(value.clone()))),
        HirExpr::Ident { symbol, .. } => {
            if let Some(name) = runtime_symbol_name(program, symbol) {
                code.push(Inst::Load(name));
            }
        }
        HirExpr::Snap { expr, .. } => emit_expr(expr, program, code),
        HirExpr::Unary {
            op: flux_syntax::UnaryOp::Neg,
            expr,
            ..
        } => {
            emit_expr(expr, program, code);
            code.push(Inst::Neg);
        }
        HirExpr::Unary {
            op: flux_syntax::UnaryOp::Not,
            expr,
            ..
        } => {
            emit_expr(expr, program, code);
            code.push(Inst::Not);
        }
        HirExpr::Unary {
            op: flux_syntax::UnaryOp::BitNot,
            expr,
            ..
        } => {
            emit_expr(expr, program, code);
            code.push(Inst::BitNot);
        }
        HirExpr::Binary {
            op, left, right, ..
        } => {
            emit_expr(left, program, code);
            match op {
                BinaryOp::And => {
                    let mut right_code = Vec::new();
                    emit_expr(right, program, &mut right_code);
                    code.push(Inst::ShortAnd(right_code));
                }
                BinaryOp::Or => {
                    let mut right_code = Vec::new();
                    emit_expr(right, program, &mut right_code);
                    code.push(Inst::ShortOr(right_code));
                }
                other => {
                    emit_expr(right, program, code);
                    code.push(match other {
                        BinaryOp::Add => Inst::Add,
                        BinaryOp::Sub => Inst::Sub,
                        BinaryOp::Mul => Inst::Mul,
                        BinaryOp::Div => Inst::Div,
                        BinaryOp::Rem => Inst::Rem,
                        BinaryOp::Eq => Inst::CmpEq,
                        BinaryOp::Ne => Inst::CmpNe,
                        BinaryOp::Lt => Inst::CmpLt,
                        BinaryOp::Le => Inst::CmpLe,
                        BinaryOp::Gt => Inst::CmpGt,
                        BinaryOp::Ge => Inst::CmpGe,
                        BinaryOp::BitAnd => Inst::BitAnd,
                        BinaryOp::BitOr => Inst::BitOr,
                        BinaryOp::BitXor => Inst::BitXor,
                        BinaryOp::Shl => Inst::Shl,
                        BinaryOp::Shr => Inst::Shr,
                        BinaryOp::And | BinaryOp::Or => unreachable!(),
                    });
                }
            }
        }
        HirExpr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            emit_expr(cond, program, code);
            let mut then_branch = Vec::new();
            emit_expr(then_expr, program, &mut then_branch);
            let mut else_branch = Vec::new();
            emit_expr(else_expr, program, &mut else_branch);
            code.push(Inst::LazyIf {
                then_branch,
                else_branch,
            });
        }
        HirExpr::Call { callee, args, span } => {
            // `a.f(x)`, now `f(a, x)`: the component's function on instance `a`.
            if !program.member_calls.is_empty() && program.member_calls.contains(span) {
                if let HirExpr::Ident { symbol, .. } = callee.as_ref() {
                    // The tuple that gives a `mut` parameter back has the span
                    // of the call it holds.
                    let name = runtime_symbol_name(program, symbol);
                    if let Some(name) = name.filter(|n| n.starts_with("__live_")) {
                        for arg in args {
                            emit_expr(arg, program, code);
                        }
                        code.push(Inst::CallMember {
                            name,
                            argc: args.len(),
                        });
                        return;
                    }
                }
            }
            // `Add(1)`: an action, made of the event's name and its values.
            if let HirExpr::Ident { symbol, .. } = callee.as_ref() {
                if let Some(event) = program
                    .names
                    .get(symbol)
                    .filter(|_| program.is_event(*symbol))
                {
                    let action = if program.waits_for_text(*symbol, args.len()) {
                        flux_std::TEXT_ACTION
                    } else {
                        flux_std::ACTION
                    };
                    code.push(Inst::Const(crate::IrValue::String(event.clone())));
                    for arg in args {
                        emit_expr(arg, program, code);
                    }
                    code.push(Inst::Call {
                        name: action.to_string(),
                        argc: args.len() + 1,
                    });
                    return;
                }
            }
            // `after(ms, Tick, v…)`: the event goes by name.
            if let HirExpr::Ident { symbol, .. } = callee.as_ref() {
                let timer = program
                    .names
                    .get(symbol)
                    .is_some_and(|n| n == "after" || n == "every")
                    && program
                        .symbols
                        .get(symbol)
                        .is_some_and(|s| s.kind == SymbolKind::Builtin);
                if let (true, Some(HirExpr::Ident { symbol: event, .. })) = (timer, args.get(1)) {
                    if let (Some(fname), Some(ename)) =
                        (program.names.get(symbol), program.names.get(event))
                    {
                        emit_expr(&args[0], program, code);
                        code.push(Inst::Const(crate::IrValue::String(ename.clone())));
                        for arg in &args[2..] {
                            emit_expr(arg, program, code);
                        }
                        code.push(Inst::Call {
                            name: fname.clone(),
                            argc: args.len(),
                        });
                        return;
                    }
                }
            }
            // A tuple is a struct with fields "0", "1", …
            if let HirExpr::Ident { symbol, .. } = callee.as_ref() {
                // A destructuring check is only for the type checker.
                let name = program.names.get(symbol).map(String::as_str);
                if name == Some(flux_hir::TUPLE_CHECK) || name == Some(flux_hir::GROUPED) {
                    if let Some(value) = args.first() {
                        emit_expr(value, program, code);
                    }
                    return;
                }
                if program.names.get(symbol).map(String::as_str) == Some(flux_hir::TUPLE) {
                    for arg in args {
                        emit_expr(arg, program, code);
                    }
                    code.push(Inst::MakeUserStruct {
                        type_name: flux_hir::TUPLE.into(),
                        fields: (0..args.len()).map(|i| i.to_string().into()).collect(),
                    });
                    return;
                }
            }
            if let HirExpr::Field { base, field, .. } = callee.as_ref() {
                // Checked programs reach here with method calls already
                // rewritten to direct calls (`flux_types::resolve_method_calls`).
                // Otherwise use the literal receiver's type, or the only impl
                // with this method name; never guess between several.
                let fn_id = if let Some(tag) = static_type_tag(base, program) {
                    program.trait_impls.get(&(tag, field.clone())).copied()
                } else {
                    let mut candidates = program
                        .trait_impls
                        .iter()
                        .filter(|((_, method), _)| method == field)
                        .map(|(_, id)| *id);
                    match (candidates.next(), candidates.next()) {
                        (Some(only), None) => Some(only),
                        _ => None,
                    }
                };
                if let Some(name) = fn_id.and_then(|id| runtime_symbol_name(program, &id)) {
                    emit_expr(base, program, code);
                    for arg in args {
                        emit_expr(arg, program, code);
                    }
                    code.push(Inst::Call {
                        name,
                        argc: 1 + args.len(),
                    });
                    return;
                }
            }
            // A declared function is called by name.
            let direct = match callee.as_ref() {
                HirExpr::Ident { symbol, .. } if is_function_symbol(symbol, program) => {
                    runtime_symbol_name(program, symbol)
                }
                HirExpr::Closure {
                    fn_symbol,
                    captures,
                    ..
                } if captures.is_empty() => runtime_symbol_name(program, fn_symbol),
                _ => None,
            };
            if let Some(name) = direct {
                for arg in args {
                    emit_expr(arg, program, code);
                }
                code.push(Inst::Call {
                    name,
                    argc: args.len(),
                });
                return;
            }
            // Any other callee is a value, evaluated before the arguments.
            emit_expr(callee, program, code);
            for arg in args {
                emit_expr(arg, program, code);
            }
            code.push(Inst::CallValue { argc: args.len() });
        }
        HirExpr::Array { elems, .. } => {
            for elem in elems {
                emit_expr(elem, program, code);
            }
            code.push(Inst::MakeArray(elems.len()));
        }
        HirExpr::EnumVariant {
            enum_name,
            variant,
            payload,
            ..
        } => {
            if let Some(p) = payload {
                emit_expr(p, program, code);
            }
            code.push(Inst::MakeUserEnum {
                type_name: enum_name.as_str().into(),
                variant: variant.as_str().into(),
                has_payload: payload.is_some(),
            });
        }
        HirExpr::StructLit { name, fields, .. } => {
            let field_names: Vec<flux_value::Name> =
                fields.iter().map(|(n, _)| n.as_str().into()).collect();
            for (_, expr) in fields {
                emit_expr(expr, program, code);
            }
            code.push(Inst::MakeUserStruct {
                type_name: name.as_str().into(),
                fields: field_names,
            });
        }
        HirExpr::Match {
            scrutinee,
            arms,
            span,
        } => {
            if arms.is_empty() {
                code.push(Inst::Const(IrValue::Unit));
                return;
            }
            // NUL cannot occur in a source identifier, so this cannot collide
            // with a user local or module binding.
            let temp = format!("\0flux_match_{}_{}", span.source.0, span.start);
            emit_expr(scrutinee, program, code);
            code.push(Inst::BindLocal {
                name: temp.clone(),
                slot: 0,
            });

            // `LazyIf` ensures that only the selected arm executes. The initial
            // Unit is an unreachable fallback after the type check verifies
            // that every enum variant (or a catch-all) is covered.
            let mut result = vec![Inst::Const(IrValue::Unit)];
            for arm in arms.iter().rev() {
                let mut then_code = Vec::new();
                emit_match_bindings(&temp, arm, program, &mut then_code);
                // An inline arm can only bind locals; a write to a source runs
                // as a statement, so that it propagates.
                let inline = arm.body.stmts.iter().all(|s| match s {
                    HirStmt::Let(_) | HirStmt::Expr(_) => true,
                    // A path runs as a statement too: it is not a binding.
                    HirStmt::Assign(a) => {
                        a.path.is_empty()
                            && !matches!(
                                program.symbols.get(&a.name).map(|symbol| symbol.kind),
                                Some(SymbolKind::Source | SymbolKind::Derived)
                            )
                    }
                    _ => false,
                });
                if inline {
                    emit_arm_body(arm, program, &mut then_code);
                } else {
                    then_code.push(Inst::Block(super::items::lower_block(&arm.body, program)));
                }
                if arm.unit {
                    then_code.push(Inst::Const(IrValue::Unit));
                } else {
                    emit_expr(&arm.expr, program, &mut then_code);
                }
                let mut cond_code = Vec::new();
                emit_match_arm_cond(&temp, arm, program, &mut cond_code);
                let else_branch = std::mem::take(&mut result);
                result = cond_code;
                result.push(Inst::LazyIf {
                    then_branch: then_code,
                    else_branch,
                });
            }
            code.extend(result);
        }
        HirExpr::Cast { expr, ty, .. } => {
            emit_expr(expr, program, code);
            code.push(Inst::Cast { ty: ty.clone() });
        }
        HirExpr::Try { expr, .. } => {
            emit_expr(expr, program, code);
            code.push(Inst::Try);
        }
        HirExpr::Index { base, index, .. } => {
            emit_expr(base, program, code);
            emit_expr(index, program, code);
            code.push(Inst::Index);
        }
        // The builtin by name: it needs no import, and the type checker
        // allows only values whose text form is defined.
        HirExpr::ToText { expr, .. } => {
            emit_expr(expr, program, code);
            code.push(Inst::Call {
                name: "to_string".into(),
                argc: 1,
            });
        }
        HirExpr::Field { base, field, span } => {
            emit_expr(base, program, code);
            // `a.n` of an instance: its member, by internal name.
            let member = if program.member_reads.is_empty() {
                None
            } else {
                program
                    .member_reads
                    .get(span)
                    .and_then(|id| program.names.get(id))
            };
            match member {
                Some(member) => code.push(Inst::Member(member.clone())),
                None => code.push(Inst::FieldGet(field.clone())),
            }
        }
        HirExpr::Closure {
            fn_symbol,
            captures,
            ..
        } => {
            if let Some(name) = runtime_symbol_name(program, fn_symbol) {
                if captures.is_empty() {
                    code.push(Inst::Const(IrValue::String(name)));
                } else {
                    emit_captures(captures, program, code);
                    code.push(Inst::MakeClosure {
                        name,
                        captures: captures.len(),
                    });
                }
            }
        }
    }
}

fn emit_captures(captures: &[flux_hir::SymbolId], program: &HirProgram, code: &mut Vec<Inst>) {
    for capture in captures {
        if let Some(name) = runtime_symbol_name(program, capture) {
            code.push(Inst::Load(name));
        }
    }
}

fn is_function_symbol(symbol: &flux_hir::SymbolId, program: &HirProgram) -> bool {
    matches!(
        program.symbols.get(symbol).map(|s| s.kind),
        Some(flux_hir::SymbolKind::Function { .. } | flux_hir::SymbolKind::Builtin) | None
    )
}
