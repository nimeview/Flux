//! Pure value helpers the VM uses: variant inspection, indexing, IR value
//! conversions, and small predicates.

use flux_ir::IrValue;
use flux_value::{ArithError, Payload};

use crate::graph::RuntimeValue;
use crate::vm::debug_assert_vm;

pub(super) fn variant_tag_eq(val: Option<&RuntimeValue>, variant: &str) -> bool {
    match val {
        Some(RuntimeValue::UserEnum(e)) => &*e.variant == variant,
        Some(RuntimeValue::Option(Some(_))) => variant == "Some",
        Some(RuntimeValue::Option(None)) => variant == "None",
        Some(RuntimeValue::Ok(_)) => variant == "Ok",
        Some(RuntimeValue::Err(_)) => variant == "Err",
        _ => false,
    }
}

pub(super) fn extract_variant_payload(
    val: Option<&RuntimeValue>,
    field: Option<&str>,
) -> RuntimeValue {
    match val {
        None => {
            debug_assert_vm(false, "VariantPayloadGet: missing value on stack");
            RuntimeValue::Unit
        }
        Some(RuntimeValue::UserEnum(e)) => {
            if let Some(field) = field {
                // `Dot { x, y }` also takes apart the struct in `Dot(Point)`.
                let fields = match &e.payload {
                    Payload::Fields(fields) => Some(fields),
                    Payload::One(RuntimeValue::UserStruct(s)) => Some(&s.fields),
                    _ => None,
                };
                if let Some(fields) = fields {
                    return match fields.get(field) {
                        Some(v) => v.clone(),
                        None => {
                            debug_assert_vm(
                                false,
                                &format!("VariantPayloadGet: field `{field}` not found"),
                            );
                            RuntimeValue::Unit
                        }
                    };
                }
                debug_assert_vm(false, "VariantPayloadGet: expected struct payload");
                RuntimeValue::Unit
            } else {
                match &e.payload {
                    Payload::One(v) => v.clone(),
                    _ => {
                        debug_assert_vm(false, "VariantPayloadGet: missing enum payload");
                        RuntimeValue::Unit
                    }
                }
            }
        }
        Some(RuntimeValue::Option(Some(inner))) => *inner.clone(),
        Some(RuntimeValue::Ok(inner)) => *inner.clone(),
        Some(RuntimeValue::Err(inner)) => *inner.clone(),
        other => {
            debug_assert_vm(
                false,
                &format!("VariantPayloadGet: expected variant value, got {other:?}"),
            );
            RuntimeValue::Unit
        }
    }
}

/// `base[index]` of an array, a map, or bytes (a `UInt8`).
pub(super) fn index_value(
    base: &RuntimeValue,
    index: &RuntimeValue,
) -> Result<RuntimeValue, ArithError> {
    if let RuntimeValue::Map(entries) = base {
        return entries.get(index).cloned().ok_or(ArithError::KeyNotFound);
    }
    let at = index.as_int().and_then(|i| usize::try_from(i).ok());
    let element = match (base, at) {
        (RuntimeValue::Array(items), Some(i)) => items.get(i).cloned(),
        (RuntimeValue::Bytes(bytes), Some(i)) => bytes.get(i).map(|b| RuntimeValue::Int {
            width: flux_value::IntWidth::U8,
            bits: u64::from(*b),
        }),
        _ => None,
    };
    element.ok_or(ArithError::IndexOutOfBounds)
}

pub(super) fn to_runtime(v: &IrValue) -> RuntimeValue {
    match v {
        IrValue::Int(n) => i64::try_from(*n)
            .map(RuntimeValue::int_i64)
            .unwrap_or_else(|_| {
                flux_value::int_from_i128(flux_value::IntWidth::U64, *n)
                    .unwrap_or(RuntimeValue::Unit)
            }),
        IrValue::Float(n) => RuntimeValue::float_f64(*n),
        IrValue::Bool(b) => RuntimeValue::Bool(*b),
        IrValue::String(s) => RuntimeValue::string(s.clone()),
        IrValue::Unit => RuntimeValue::Unit,
    }
}

pub(super) fn code_has_lazy_if(code: &[flux_ir::Inst]) -> bool {
    use flux_ir::Inst;
    code.iter().any(|inst| match inst {
        Inst::LazyIf { .. } => true,
        Inst::ShortAnd(inner) | Inst::ShortOr(inner) => code_has_lazy_if(inner),
        _ => false,
    })
}

/// Whether code may read an instance's member: it does (`a.n`), or it calls
/// a function, which may.
pub(super) fn code_may_read_members(code: &[flux_ir::Inst]) -> bool {
    use flux_ir::Inst;
    code.iter().any(|inst| match inst {
        Inst::Member(_) | Inst::Call { .. } | Inst::CallValue { .. } | Inst::CallMember { .. } => {
            true
        }
        Inst::LazyIf {
            then_branch,
            else_branch,
        } => code_may_read_members(then_branch) || code_may_read_members(else_branch),
        Inst::ShortAnd(inner) | Inst::ShortOr(inner) => code_may_read_members(inner),
        Inst::Block(_) => true,
        _ => false,
    })
}

pub(super) fn eval_const(expr: &Option<IrValue>) -> Option<RuntimeValue> {
    expr.as_ref().map(to_runtime)
}

/// A function's name as the source wrote it (`__mod_1__f`, `__closure_0`);
/// a method's with its type, `Element.class`.
pub(super) fn display_fn_name(name: &str) -> String {
    if name.starts_with("__closure_") {
        return "<closure>".to_string();
    }
    if let Some(method) = name.strip_prefix("__impl__") {
        let method = flux_value::type_display_name(method);
        return method.replacen('_', ".", 1);
    }
    match name
        .strip_prefix("__mod_")
        .and_then(|rest| rest.split_once("__"))
    {
        Some((_, base)) => base.to_string(),
        None => name.to_string(),
    }
}
