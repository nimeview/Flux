use crate::ops::float_to_f64;
use crate::{deep_recursion, int_to_i128, Fields, Payload, Value};

/// Fully renders a value, including nested arrays and struct/enum fields.
pub fn render(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

/// Writes into one buffer: rendering each level into its own string copied
/// every inner level again, quadratic on a long recursive value.
fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::Int { width, bits } => {
            let n = int_to_i128(*width, *bits);
            // 64-bit text is several times cheaper to make than 128-bit.
            match i64::try_from(n) {
                Ok(n) => out.push_str(&n.to_string()),
                Err(_) => out.push_str(&n.to_string()),
            }
        }
        Value::Float { width, bits } => out.push_str(&float_text(float_to_f64(*width, *bits))),
        Value::Char(c) => {
            out.push('\'');
            out.push_str(&c.to_string());
            out.push('\'');
        }
        Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
        Value::String(v) => {
            out.push('"');
            out.push_str(v);
            out.push('"');
        }
        Value::Unit => out.push_str("()"),
        // `Counter#3`: the component and the instance's number.
        Value::Instance(instance) => {
            out.push_str(crate::type_display_name(&instance.type_name));
            out.push('#');
            out.push_str(&instance.id.to_string());
        }
        // `Bytes[1, 2, 255]`: each byte as a number.
        Value::Bytes(bytes) => {
            out.push_str("Bytes[");
            for (i, b) in bytes.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&b.to_string());
            }
            out.push(']');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(out, item);
            }
            out.push(']');
        }
        // A tuple: a struct of this name with fields "0", "1", ….
        Value::UserStruct(s) if &*s.type_name == TUPLE_TYPE => deep_recursion(|| {
            out.push('(');
            for i in 0..s.fields.len() {
                if i > 0 {
                    out.push_str(", ");
                }
                if let Some(value) = s.fields.get(&i.to_string()) {
                    write_value(out, value);
                }
            }
            out.push(')');
        }),
        // An action is written like the event it sends: `Add(1)`, or
        // `Edit(1, _)` when a field gives the last value.
        Value::UserStruct(s) if [ACTION_TYPE, TEXT_ACTION_TYPE].contains(&&*s.type_name) => {
            if let Some(Value::String(event)) = s.fields.get("event") {
                out.push_str(&binding_display_name(event));
            }
            out.push('(');
            if let Some(Value::Array(values)) = s.fields.get("values") {
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_value(out, value);
                }
                if &*s.type_name == TEXT_ACTION_TYPE {
                    out.push_str(if values.is_empty() { "_" } else { ", _" });
                }
            }
            out.push(')');
        }
        Value::UserStruct(s) => deep_recursion(|| {
            out.push_str(type_display_name(&s.type_name));
            write_fields(out, &s.fields);
        }),
        Value::UserEnum(e) => deep_recursion(|| {
            out.push_str(type_display_name(&e.type_name));
            out.push_str("::");
            out.push_str(&e.variant);
            match &e.payload {
                Payload::None => {}
                Payload::One(v) => write_wrapped(out, "", v),
                // A struct variant: `Shape::Rect { h: 3, w: 2 }`.
                Payload::Fields(fields) => write_fields(out, fields),
            }
        }),
        Value::Closure(_) => out.push_str("<closure>"),
        Value::Option(None) => out.push_str("None"),
        Value::Option(Some(v)) => write_wrapped(out, "Some", v),
        Value::Ok(v) => write_wrapped(out, "Ok", v),
        Value::Err(v) => write_wrapped(out, "Err", v),
        Value::Map(entries) => {
            out.push('{');
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(out, k);
                out.push_str(": ");
                write_value(out, v);
            }
            out.push('}');
        }
    }
}

/// ` { h: 3, w: 2 }`, by name.
fn write_fields(out: &mut String, fields: &Fields) {
    out.push_str(" { ");
    for (i, (name, value)) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(name);
        out.push_str(": ");
        write_value(out, value);
    }
    out.push_str(" }");
}

fn write_wrapped(out: &mut String, name: &str, value: &Value) {
    out.push_str(name);
    out.push('(');
    write_value(out, value);
    out.push(')');
}

/// A finite float always shows a decimal point (`5.0`, not `5`), so its type
/// is visible in output; `inf`, `-inf`, and `NaN` print as themselves.
fn float_text(f: f64) -> String {
    let text = f.to_string();
    if f.is_finite() && !text.contains(['.', 'e', 'E']) {
        format!("{text}.0")
    } else {
        text
    }
}

/// The type name a tuple value carries (the compiler's `flux_hir::TUPLE`).
pub const TUPLE_TYPE: &str = "\0tuple";

/// The type name an action carries: fields `event`, `values`, and `receiver`,
/// the number of the instance whose event it is.
pub const ACTION_TYPE: &str = "\0action";

/// The type of an action that waits for its last value, a text.
pub const TEXT_ACTION_TYPE: &str = "\0text_action";

/// The struct name a struct variant's fields carry (the compiler's
/// `flux_hir::VARIANT_FIELDS`).
pub const VARIANT_FIELDS_TYPE: &str = "\0fields";

/// The name a type is declared with: a type of an imported module is kept
/// as `__mod_<index>__<Name>`, which prints as `Name`.
/// A binding's name as the source wrote it: a component's member
/// `__live_Counter__n` (of an instance, `__live_Counter__n#3`) is
/// `Counter.n`; any other name is itself, without a module prefix.
pub fn binding_display_name(name: &str) -> String {
    let name = name.split('#').next().unwrap_or(name);
    match name
        .strip_prefix("__live_")
        .and_then(|rest| rest.rsplit_once("__"))
    {
        Some((component, member)) => format!("{}.{member}", type_display_name(component)),
        None => type_display_name(name).to_string(),
    }
}

pub fn type_display_name(name: &str) -> &str {
    name.strip_prefix("__mod_")
        .and_then(|rest| rest.split_once("__"))
        .filter(|(index, _)| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        .map_or(name, |(_, declared)| declared)
}
