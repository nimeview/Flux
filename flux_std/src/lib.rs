//! Flux standard library — builtin names and native implementations.

mod io;
mod math;
pub mod methods;
mod modules;
mod os;
mod str_ext;

pub use modules::{
    available_on, export_in_std_module, is_std_module, module_available_on, set_target,
    std_module_exports, std_module_name, target, Target, STD_MODULES,
};

use flux_value::MapKey;
pub use flux_value::Value;
pub use os::take_exit_code;

/// Declares the library's function names: the list, and a check that the
/// compiler turns into a fast `match` instead of a scan of the list.
macro_rules! builtin_fns {
    ($($name:literal),* $(,)?) => {
        pub const BUILTIN_FNS: &[&str] = &[$($name),*];

        fn is_listed_builtin(name: &str) -> bool {
            matches!(name, $($name)|*)
        }
    };
}

builtin_fns![
    "print",
    "println",
    "eprint",
    "eprintln",
    "args",
    "len",
    "range",
    "push",
    "set",
    "map_new",
    "map_has",
    "map_remove",
    "map_keys",
    "map_values",
    "pop",
    "get",
    "map",
    "filter",
    "reduce",
    "str_len",
    "str_split",
    "str_chars",
    "str_contains",
    "str_trim",
    "str_join",
    "str_starts_with",
    "str_ends_with",
    "str_replace",
    "str_to_lower",
    "str_to_upper",
    "to_string",
    "parse_int",
    "parse_float",
    "abs",
    "min",
    "max",
    "clamp",
    "sqrt",
    "floor",
    "ceil",
    "pow",
    "assert",
    "assert_eq",
    "read_line",
    "read_file",
    "write_file",
    "append_file",
    "file_exists",
    "read_stdin",
    "read_bytes",
    "write_bytes",
    "bytes",
    "env_var",
    "current_dir",
    "list_dir",
    "is_dir",
    "create_dir",
    "remove_file",
    "remove_dir",
    "path_join",
    "file_name",
    "extension",
    "parent",
    "exit",
    "run",
    "now",
    "after",
    "every",
    "cancel",
    "stop",
    "Some",
    "None",
    "Ok",
    "Err",
];

/// Pure intrinsics eligible for JIT libcalls (no I/O, no HOF).
pub const PURE_INTRINSICS: &[&str] = &[
    "len",
    "range",
    "abs",
    "min",
    "max",
    "clamp",
    "sqrt",
    "floor",
    "ceil",
    "pow",
    "str_len",
    "str_contains",
    "str_starts_with",
    "str_ends_with",
    "str_to_lower",
    "str_to_upper",
    "to_string",
];

/// Builtin calls with side effects (I/O, printing) — forbidden in derived expressions.
pub const SIDE_EFFECT_BUILTINS: &[&str] = &[
    "print",
    "println",
    "eprint",
    "eprintln",
    "args",
    "read_line",
    "read_file",
    "write_file",
    "append_file",
    "read_stdin",
    "read_bytes",
    "write_bytes",
    "env_var",
    "current_dir",
    "list_dir",
    "is_dir",
    "create_dir",
    "remove_file",
    "remove_dir",
    "exit",
    "run",
    "now",
    "after",
    "every",
    "cancel",
    "stop",
];

/// The `time` functions that schedule events: the executor runs them, as
/// they change its timers.
pub const TIMER_FNS: &[&str] = &["after", "every", "cancel", "stop"];

pub const HOF_FNS: &[&str] = &["map", "filter", "reduce"];

pub fn is_hof(name: &str) -> bool {
    matches!(name, "map" | "filter" | "reduce")
        || (name.starts_with('\0') && methods::METHOD_HOFS.contains(&name))
}

/// Whether `name` is one of [`TIMER_FNS`].
pub fn is_timer_fn(name: &str) -> bool {
    matches!(name, "after" | "every" | "cancel" | "stop")
}

/// Returns `true` if `name` is a builtin function.
pub fn is_builtin_fn(name: &str) -> bool {
    is_listed_builtin(name) || (name.starts_with('\0') && methods::METHOD_FNS.contains(&name))
}

/// Call a builtin function. Returns `None` if `name` is not a builtin.
/// Like [`call_builtin`], but reports runtime errors (e.g. a `range` longer than
/// [`flux_value::MAX_COLLECTION_LEN`]) instead of returning a placeholder value.
pub fn call_builtin_checked(
    name: &str,
    args: &[Value],
) -> Option<Result<Value, flux_value::ArithError>> {
    if name.starts_with('\0') {
        return methods::call(name, args);
    }
    match name {
        "assert" => return Some(math::assert(args.first()?)),
        "abs" if matches!(args.first(), Some(Value::Int { .. })) => {
            return Some(math::abs_int(args.first()?))
        }
        "assert_eq" => return Some(math::assert_eq(args.first()?, args.get(1)?)),
        "exit" => return Some(os::exit(int_arg(args.first()))),
        // `bytes([1, 2])`: each element must fit a byte.
        "bytes" => {
            let Value::Array(items) = args.first()? else {
                return None;
            };
            let bytes: Option<Vec<u8>> = items
                .iter()
                .map(|v| v.as_int().and_then(|n| u8::try_from(n).ok()))
                .collect();
            return Some(
                bytes
                    .map(|b| Value::Bytes(std::sync::Arc::new(b)))
                    .ok_or(flux_value::ArithError::CastOutOfRange),
            );
        }
        // Integer operands promote like arithmetic does; a value that does not
        // fit the promoted width (`min(-1, 0u64)`) is the same overflow error
        // as `-1 + 0u64`, not a missing result.
        "min" | "max" | "clamp" if args.iter().all(|a| matches!(a, Value::Int { .. })) => {
            return Some(call_builtin(name, args).ok_or(flux_value::ArithError::Overflow));
        }
        _ => {}
    }
    // `set(m, k, v)` on a map inserts or replaces `k`.
    if name == "set" {
        if let (Some(Value::Map(entries)), Some(k), Some(v)) =
            (args.first(), args.get(1), args.get(2))
        {
            let key = MapKey::of(k)?;
            if !entries.contains_key(&key) && entries.len() as u64 >= flux_value::MAX_COLLECTION_LEN
            {
                return Some(Err(flux_value::ArithError::AllocationLimit));
            }
            let mut entries = (**entries).clone();
            entries.insert(key, (k.clone(), v.clone()));
            return Some(Ok(Value::Map(std::sync::Arc::new(entries))));
        }
    }
    // `set(xs, i, v)`: `xs` with element `i` replaced; `i` must be in range.
    if name == "set" {
        let (Some(Value::Array(items)), Some(i), Some(v)) =
            (args.first(), int_arg(args.get(1)), args.get(2))
        else {
            return None;
        };
        let Some(i) = usize::try_from(i).ok().filter(|&i| i < items.len()) else {
            return Some(Err(flux_value::ArithError::IndexOutOfBounds));
        };
        let mut items = items.to_vec();
        items[i] = v.clone();
        return Some(Ok(Value::array(items)));
    }
    // Arrays stay within the collection limit, as `range` does.
    if name == "push" {
        if let Some(Value::Array(items)) = args.first() {
            if items.len() as u64 >= flux_value::MAX_COLLECTION_LEN {
                return Some(Err(flux_value::ArithError::AllocationLimit));
            }
        }
    }
    if name == "range" {
        let (start, end, step) = range_args(args)?;
        return Some(
            flux_value::int_range(start, end, step)
                .map(|items| Value::array(items.into_iter().map(Value::int_i64).collect())),
        );
    }
    call_builtin(name, args).map(Ok)
}

/// `range(end)`, `range(start, end)`, or `range(start, end, step)`.
fn range_args(args: &[Value]) -> Option<(i64, i64, i64)> {
    Some(match args.len() {
        0 => (0, 0, 1),
        1 => (0, int_arg(args.first())?, 1),
        2 => (int_arg(args.first())?, int_arg(args.get(1))?, 1),
        _ => (
            int_arg(args.first())?,
            int_arg(args.get(1))?,
            int_arg(args.get(2))?,
        ),
    })
}

thread_local! {
    static FAILURE_DETAIL: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Records extra text for the next runtime error on this thread (e.g. the
/// values an `assert_eq` compared); the runtime takes it when it raises.
pub fn set_failure_detail(detail: String) {
    FAILURE_DETAIL.with(|d| *d.borrow_mut() = Some(detail));
}

pub fn take_failure_detail() -> Option<String> {
    FAILURE_DETAIL.with(|d| d.borrow_mut().take())
}

static PROGRAM_ARGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Sets what `args()` returns: the arguments after `--` in
/// `flux run file.fl -- a b`. Only the first call takes effect.
pub fn set_program_args(args: Vec<String>) {
    let _ = PROGRAM_ARGS.set(args);
}

fn program_args() -> Vec<String> {
    PROGRAM_ARGS.get().cloned().unwrap_or_default()
}

/// What `print`/`println` write: a top-level string as its raw text; any other
/// value (including strings nested in arrays) in its quoted display form.
fn print_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.to_string(),
        other => other.display_string(),
    }
}

/// A builtin that cannot fail on values of the right types.
pub type Direct = fn(&[Value]) -> Option<Value>;

/// The builtins called most, for a caller that looks a name up once and
/// calls it many times. [`call_builtin_checked`] runs the same functions.
pub fn direct(name: &str) -> Option<Direct> {
    Some(match name {
        "to_string" => to_string,
        "str_len" => str_len,
        "str_contains" => str_contains,
        "str_starts_with" => |args| str_ext::starts_with(args.first()?, args.get(1)?),
        "str_ends_with" => |args| str_ext::ends_with(args.first()?, args.get(1)?),
        "\0get_or" => methods::get_or,
        _ => return None,
    })
}

fn to_string(args: &[Value]) -> Option<Value> {
    Some(match args.first()? {
        Value::String(s) => Value::String(s.clone()),
        Value::Int {
            width: flux_value::IntWidth::I64,
            bits,
        } => Value::String(flux_value::Text::of(*bits as i64)),
        other => Value::string(other.display_string()),
    })
}

fn str_len(args: &[Value]) -> Option<Value> {
    Some(Value::int_i64(match args.first()? {
        Value::String(s) => s.chars().count() as i64,
        _ => 0,
    }))
}

fn str_contains(args: &[Value]) -> Option<Value> {
    Some(Value::Bool(match (args.first(), args.get(1)) {
        (Some(Value::String(h)), Some(Value::String(n))) => h.contains(n.as_str()),
        _ => false,
    }))
}

pub fn call_builtin(name: &str, args: &[Value]) -> Option<Value> {
    match name {
        "print" | "println" | "eprint" | "eprintln" => {
            let mut text = args.first().map(print_text).unwrap_or_default();
            if name.ends_with("ln") {
                text.push('\n');
            }
            // `print!` panics when the reader has gone away (`flux run app.fl |
            // head`); a closed stream just drops the output instead.
            use std::io::Write;
            let _ = if name.starts_with('e') {
                std::io::stderr().write_all(text.as_bytes())
            } else {
                std::io::stdout().write_all(text.as_bytes())
            };
            Some(Value::Unit)
        }
        "args" => Some(Value::array(
            program_args().into_iter().map(Value::string).collect(),
        )),
        "len" => {
            let n = match args.first()? {
                Value::String(s) => s.chars().count() as i64,
                Value::Array(a) => a.len() as i64,
                Value::Map(m) => m.len() as i64,
                _ => return Some(Value::int_i64(0)),
            };
            Some(Value::int_i64(n))
        }
        // Over-long ranges are an error only through `call_builtin_checked`.
        "range" => call_builtin_checked(name, args)?.ok(),
        "push" => {
            let arr = match args.first()? {
                Value::Array(a) => a.to_vec(),
                _ => vec![],
            };
            let val = args.get(1).cloned().unwrap_or(Value::Unit);
            let mut out = arr;
            out.push(val);
            Some(Value::array(out))
        }
        // `get(xs, i)`: `Some(xs[i])` when `0 <= i < len(xs)`, otherwise `None`.
        "get" => {
            let item = match (args.first()?, args.get(1)) {
                (Value::Map(entries), Some(k)) => MapKey::of(k)
                    .and_then(|key| entries.get(&key))
                    .map(|(_, v)| v.clone()),
                (Value::Array(items), k) => int_arg(k)
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| items.get(i))
                    .cloned(),
                _ => None,
            };
            Some(Value::Option(item.map(Box::new)))
        }
        // `Map[K, V]` operations. Keys are ordered (integers by value, strings
        // by code point), so `map_keys`/`map_values` are deterministic.
        "map_new" => Some(Value::Map(Default::default())),
        "map_has" => match (args.first()?, args.get(1)?) {
            (Value::Map(entries), k) => Some(Value::Bool(
                MapKey::of(k).is_some_and(|key| entries.contains_key(&key)),
            )),
            _ => Some(Value::Bool(false)),
        },
        "map_remove" => match (args.first()?, args.get(1)?) {
            (Value::Map(entries), k) => {
                let mut entries = (**entries).clone();
                if let Some(key) = MapKey::of(k) {
                    entries.remove(&key);
                }
                Some(Value::Map(std::sync::Arc::new(entries)))
            }
            _ => None,
        },
        "map_keys" => match args.first()? {
            Value::Map(entries) => Some(Value::array(
                entries.values().map(|(k, _)| k.clone()).collect(),
            )),
            _ => Some(Value::array(vec![])),
        },
        "map_values" => match args.first()? {
            Value::Map(entries) => Some(Value::array(
                entries.values().map(|(_, v)| v.clone()).collect(),
            )),
            _ => Some(Value::array(vec![])),
        },
        "pop" => {
            let mut arr = match args.first()? {
                Value::Array(a) => a.to_vec(),
                _ => vec![],
            };
            // `fn([T]) -> [T]` (SPEC): the array without its last element.
            arr.pop();
            Some(Value::array(arr))
        }
        // `map`/`filter`/`reduce` are higher-order and need to invoke user functions
        // or closures, which this value-only builtin layer can't do. The VM
        // (`flux-runtime/src/exec.rs::call_function`) intercepts these names before
        // ever reaching `call_builtin`, so they're intentionally unhandled here.
        "str_len" => str_len(args),
        // One string per character (Unicode scalar value); `str_split(s, "")`
        // also yields empty strings at both ends.
        "str_chars" => match args.first()? {
            Value::String(s) => Some(Value::array(
                s.chars().map(|c| Value::string(c.to_string())).collect(),
            )),
            _ => Some(Value::array(vec![])),
        },
        "str_split" => {
            let s = match args.first()? {
                Value::String(s) => s,
                _ => return Some(Value::array(vec![])),
            };
            let sep = match args.get(1)? {
                Value::String(s) => s.as_str(),
                _ => " ",
            };
            let parts: Vec<Value> = s.split(sep).map(Value::string).collect();
            Some(Value::array(parts))
        }
        "str_contains" => str_contains(args),
        "str_trim" => {
            let s = match args.first()? {
                Value::String(s) => s.trim().to_string(),
                _ => String::new(),
            };
            Some(Value::string(s))
        }
        "str_join" => {
            let arr = match args.first()? {
                Value::Array(a) => a,
                _ => return Some(Value::string(String::new())),
            };
            let sep = match args.get(1) {
                Some(Value::String(s)) => s.as_str(),
                _ => "",
            };
            let mut text = String::new();
            for (i, v) in arr.iter().enumerate() {
                if i > 0 {
                    text.push_str(sep);
                }
                match v {
                    Value::String(s) => text.push_str(s),
                    other => text.push_str(&other.display_string()),
                }
            }
            Some(Value::string(text))
        }
        "str_starts_with" => Some(str_ext::starts_with(args.first()?, args.get(1)?)?),
        "str_ends_with" => Some(str_ext::ends_with(args.first()?, args.get(1)?)?),
        "str_replace" => Some(str_ext::replace(args.first()?, args.get(1)?, args.get(2)?)?),
        "str_to_lower" => Some(str_ext::to_lower(args.first()?)?),
        "str_to_upper" => Some(str_ext::to_upper(args.first()?)?),
        "to_string" => to_string(args),
        "parse_int" => Some(str_ext::parse_int(args.first()?)),
        "parse_float" => Some(str_ext::parse_float(args.first()?)),
        "abs" => math::abs(args.first()?),
        "min" => math::min(args.first()?, args.get(1)?),
        "max" => math::max(args.first()?, args.get(1)?),
        "clamp" => math::clamp(args.first()?, args.get(1)?, args.get(2)?),
        "sqrt" => math::sqrt(args.first()?),
        "floor" => math::floor(args.first()?),
        "ceil" => math::ceil(args.first()?),
        "pow" => math::pow(args.first()?, args.get(1)?),
        // Assertion failures are errors; only `call_builtin_checked` reports them.
        "assert" => math::assert(args.first()?).ok(),
        "assert_eq" => math::assert_eq(args.first()?, args.get(1)?).ok(),
        "read_line" => Some(io::read_line()),
        // Milliseconds since 1970-01-01 UTC.
        "now" => Some(Value::int_i64(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64),
        )),
        "read_stdin" => Some(os::read_stdin()),
        "read_bytes" => Some(os::read_bytes(str_arg(args.first())?)),
        "write_bytes" => match args.get(1)? {
            Value::Bytes(b) => Some(os::write_bytes(str_arg(args.first())?, b)),
            _ => None,
        },
        "env_var" => Some(os::env_var(str_arg(args.first())?)),
        "current_dir" => Some(os::current_dir()),
        "list_dir" => Some(os::list_dir(str_arg(args.first())?)),
        "is_dir" => Some(os::is_dir(str_arg(args.first())?)),
        "create_dir" => Some(os::create_dir(str_arg(args.first())?)),
        "remove_file" => Some(os::remove_file(str_arg(args.first())?)),
        "remove_dir" => Some(os::remove_dir(str_arg(args.first())?)),
        "path_join" => Some(os::path_join(str_arg(args.first())?, str_arg(args.get(1))?)),
        "file_name" => Some(os::file_name(str_arg(args.first())?)),
        "extension" => Some(os::extension(str_arg(args.first())?)),
        "parent" => Some(os::parent(str_arg(args.first())?)),
        "run" => match args.get(1)? {
            Value::Array(items) => Some(os::run(str_arg(args.first())?, items)),
            _ => None,
        },
        "read_file" => {
            let path = match args.first()? {
                Value::String(s) => s.as_str(),
                _ => return None,
            };
            Some(io::read_file(path))
        }
        "write_file" => {
            let path = match args.first()? {
                Value::String(s) => s.as_str(),
                _ => return None,
            };
            let contents = match args.get(1)? {
                Value::String(s) => s.as_str(),
                _ => return None,
            };
            Some(io::write_file(path, contents))
        }
        "append_file" => {
            let path = match args.first()? {
                Value::String(s) => s.as_str(),
                _ => return None,
            };
            let contents = match args.get(1)? {
                Value::String(s) => s.as_str(),
                _ => return None,
            };
            Some(io::append_file(path, contents))
        }
        "file_exists" => {
            let path = match args.first()? {
                Value::String(s) => s.as_str(),
                _ => return Some(Value::Bool(false)),
            };
            Some(io::file_exists(path))
        }
        "Some" => {
            let inner = args.first().cloned().unwrap_or(Value::Unit);
            Some(Value::Option(Some(Box::new(inner))))
        }
        "None" => Some(Value::Option(None)),
        "Ok" => {
            let inner = args.first().cloned().unwrap_or(Value::Unit);
            Some(Value::Ok(Box::new(inner)))
        }
        "Err" => {
            let inner = args
                .first()
                .cloned()
                .unwrap_or(Value::string(String::new()));
            Some(Value::Err(Box::new(inner)))
        }
        _ => None,
    }
}

fn str_arg(v: Option<&Value>) -> Option<&str> {
    match v? {
        Value::String(s) => Some(s.as_str()),
        _ => None,
    }
}

fn int_arg(v: Option<&Value>) -> Option<i64> {
    v?.as_int()
}
