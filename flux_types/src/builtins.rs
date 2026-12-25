use crate::Type;

/// All builtin function names.
pub const BUILTIN_FNS: &[&str] = flux_std::BUILTIN_FNS;

/// Type signature of a builtin function, if known.
/// Parameter and result types of the library functions for the operating
/// system (`env`, `fs`, `path`, `process`, `read_stdin`): each has one
/// signature, which both a call and the function used as a value follow.
pub fn os_signature(name: &str) -> Option<(Vec<Type>, Type)> {
    let s = || Type::String;
    let result = |ok: Type| Type::Result {
        ok: Box::new(ok),
        err: Box::new(Type::String),
    };
    let option = |t: Type| Type::Option(Box::new(t));
    Some(match name {
        "read_stdin" | "current_dir" => (vec![], result(s())),
        "read_bytes" => (vec![s()], result(Type::Bytes)),
        "write_bytes" => (vec![s(), Type::Bytes], result(Type::Unit)),
        "\0allowed_element" | "\0allowed_attribute" => (vec![s()], s()),
        "bytes" => (vec![Type::Array(Box::new(Type::Int))], Type::Bytes),
        "env_var" => (vec![s()], option(s())),
        "list_dir" => (vec![s()], result(Type::Array(Box::new(s())))),
        "is_dir" => (vec![s()], Type::Bool),
        "create_dir" | "remove_file" | "remove_dir" => (vec![s()], result(Type::Unit)),
        "path_join" => (vec![s(), s()], s()),
        "file_name" | "extension" | "parent" => (vec![s()], option(s())),
        "exit" => (vec![Type::Int], Type::Unit),
        "now" => (vec![], Type::Int),
        "cancel" => (vec![Type::Int], Type::Unit),
        "stop" => (vec![], Type::Unit),
        "run" => (
            vec![s(), Type::Array(Box::new(s()))],
            result(Type::Tuple(vec![Type::Int, s(), s()])),
        ),
        _ => return None,
    })
}

pub fn builtin_fn_type(name: &str) -> Option<Type> {
    if let Some((params, ret)) = os_signature(name) {
        return Some(Type::Func {
            params,
            ret: Box::new(ret),
        });
    }
    match name {
        "print" | "println" | "eprint" | "eprintln" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Unit),
        }),
        "args" => Some(Type::Func {
            params: vec![],
            ret: Box::new(Type::Array(Box::new(Type::String))),
        }),
        "len" => Some(Type::Func {
            params: vec![Type::Array(Box::new(Type::Int))],
            ret: Box::new(Type::Int),
        }),
        "range" => Some(Type::Func {
            params: vec![Type::Int],
            ret: Box::new(Type::Array(Box::new(Type::Int))),
        }),
        "push" => Some(Type::Func {
            params: vec![Type::Array(Box::new(Type::Int)), Type::Int],
            ret: Box::new(Type::Array(Box::new(Type::Int))),
        }),
        "set" => Some(Type::Func {
            params: vec![
                Type::Array(Box::new(Type::Var("T".into()))),
                Type::Int,
                Type::Var("T".into()),
            ],
            ret: Box::new(Type::Array(Box::new(Type::Var("T".into())))),
        }),
        "map_new" => Some(Type::Func {
            params: vec![],
            ret: Box::new(Type::Map {
                key: Box::new(Type::Var("K".into())),
                value: Box::new(Type::Var("V".into())),
            }),
        }),
        "get" => Some(Type::Func {
            params: vec![Type::Array(Box::new(Type::Var("T".into()))), Type::Int],
            ret: Box::new(Type::Option(Box::new(Type::Var("T".into())))),
        }),
        "pop" => Some(Type::Func {
            params: vec![Type::Array(Box::new(Type::Int))],
            ret: Box::new(Type::Array(Box::new(Type::Int))),
        }),
        // Signatures below are illustrative placeholders using `Type::Var` for the
        // element type `T` / accumulator `U`. Actual call sites are type-checked
        // parametrically in `check::infer_builtin_call`, which infers `T`/`U` from
        // the argument expressions rather than relying on this fixed signature.
        "map" => Some(Type::Func {
            params: vec![
                Type::Array(Box::new(Type::Var("T".into()))),
                Type::Func {
                    params: vec![Type::Var("T".into())],
                    ret: Box::new(Type::Var("U".into())),
                },
            ],
            ret: Box::new(Type::Array(Box::new(Type::Var("U".into())))),
        }),
        "filter" => Some(Type::Func {
            params: vec![
                Type::Array(Box::new(Type::Var("T".into()))),
                Type::Func {
                    params: vec![Type::Var("T".into())],
                    ret: Box::new(Type::Bool),
                },
            ],
            ret: Box::new(Type::Array(Box::new(Type::Var("T".into())))),
        }),
        "reduce" => Some(Type::Func {
            params: vec![
                Type::Array(Box::new(Type::Var("T".into()))),
                Type::Var("U".into()),
                Type::Func {
                    params: vec![Type::Var("U".into()), Type::Var("T".into())],
                    ret: Box::new(Type::Var("U".into())),
                },
            ],
            ret: Box::new(Type::Var("U".into())),
        }),
        "str_join" => Some(Type::Func {
            params: vec![Type::Array(Box::new(Type::String)), Type::String],
            ret: Box::new(Type::String),
        }),
        "str_len" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Int),
        }),
        "str_chars" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Array(Box::new(Type::String))),
        }),
        "str_split" => Some(Type::Func {
            params: vec![Type::String, Type::String],
            ret: Box::new(Type::Array(Box::new(Type::String))),
        }),
        "str_contains" => Some(Type::Func {
            params: vec![Type::String, Type::String],
            ret: Box::new(Type::Bool),
        }),
        "str_trim" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::String),
        }),
        "to_string" => Some(Type::Func {
            params: vec![Type::Var("T".into())],
            ret: Box::new(Type::String),
        }),
        "parse_int" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Result {
                ok: Box::new(Type::Int64),
                err: Box::new(Type::String),
            }),
        }),
        "parse_float" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Result {
                ok: Box::new(Type::Float64),
                err: Box::new(Type::String),
            }),
        }),
        "read_line" => Some(Type::Func {
            params: vec![],
            ret: Box::new(Type::Result {
                ok: Box::new(Type::String),
                err: Box::new(Type::String),
            }),
        }),
        "read_file" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Result {
                ok: Box::new(Type::String),
                err: Box::new(Type::String),
            }),
        }),
        "write_file" | "append_file" => Some(Type::Func {
            params: vec![Type::String, Type::String],
            ret: Box::new(Type::Result {
                ok: Box::new(Type::Unit),
                err: Box::new(Type::String),
            }),
        }),
        "file_exists" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Bool),
        }),
        "Some" => Some(Type::Func {
            params: vec![Type::Int],
            ret: Box::new(Type::Option(Box::new(Type::Int))),
        }),
        "None" => Some(Type::Func {
            params: vec![],
            ret: Box::new(Type::Option(Box::new(Type::Unit))),
        }),
        "Ok" => Some(Type::Func {
            params: vec![Type::Int],
            ret: Box::new(Type::Result {
                ok: Box::new(Type::Int),
                err: Box::new(Type::String),
            }),
        }),
        "Err" => Some(Type::Func {
            params: vec![Type::String],
            ret: Box::new(Type::Result {
                ok: Box::new(Type::Int),
                err: Box::new(Type::String),
            }),
        }),
        _ => None,
    }
}

pub fn is_builtin_fn(name: &str) -> bool {
    flux_std::is_builtin_fn(name)
}
