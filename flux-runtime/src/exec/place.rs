//! Updating one part of a value: `p.x = v`, `grid[i][j] = v`, `xs[i] += v`.
//!
//! Arrays, maps, and structs are shared and copied on write, so only the
//! containers on the path that another value still holds are copied. The part
//! changes only once the whole path is known to be valid: a failure leaves the
//! value as it was. For `part op= v` the caller reads the old part with
//! [`get`] before evaluating `v`, then stores the combined value.

use flux_value::ArithError;

use crate::RuntimeValue;

/// A step of the path, with its index already evaluated.
pub(super) enum Key<'a> {
    Index(RuntimeValue),
    Field(&'a str),
}

/// The part of `root` that `path` names.
pub(super) fn get(root: &RuntimeValue, path: &[Key<'_>]) -> Result<RuntimeValue, ArithError> {
    let mut part = root;
    for key in path {
        part = match (key, part) {
            (Key::Index(index), RuntimeValue::Array(items)) => index
                .as_int()
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| items.get(i))
                .ok_or(ArithError::IndexOutOfBounds)?,
            (Key::Index(index), RuntimeValue::Map(entries)) => {
                entries.get(index).ok_or(ArithError::KeyNotFound)?
            }
            (Key::Field(field), RuntimeValue::UserStruct(s)) => {
                s.fields.get(field).ok_or(ArithError::KeyNotFound)?
            }
            _ => {
                debug_assert!(false, "a place path through a value without parts");
                return Err(ArithError::IndexOutOfBounds);
            }
        };
    }
    Ok(part.clone())
}

/// Replaces the part of `root` that `path` names with `value`.
pub(super) fn update(
    root: &mut RuntimeValue,
    path: &[Key<'_>],
    value: RuntimeValue,
) -> Result<(), ArithError> {
    let Some((first, rest)) = path.split_first() else {
        *root = value;
        return Ok(());
    };
    match (first, root) {
        (Key::Index(index), RuntimeValue::Array(items)) => {
            let at = index
                .as_int()
                .and_then(|i| usize::try_from(i).ok())
                .filter(|&i| i < items.len())
                .ok_or(ArithError::IndexOutOfBounds)?;
            update(&mut std::sync::Arc::make_mut(items)[at], rest, value)
        }
        (Key::Index(index), RuntimeValue::Map(entries)) => {
            // `m[k] = v` adds `k`; anything deeper needs it to be there.
            if rest.is_empty() {
                return std::sync::Arc::make_mut(entries).insert(index.clone(), value);
            }
            if !entries.contains_key(index) {
                return Err(ArithError::KeyNotFound);
            }
            let part = std::sync::Arc::make_mut(entries)
                .get_mut(index)
                .ok_or(ArithError::KeyNotFound)?;
            update(part, rest, value)
        }
        (Key::Field(field), RuntimeValue::UserStruct(fields)) => {
            if !fields.fields.contains_key(field) {
                debug_assert!(false, "field `{field}` checked by the type checker");
                return Err(ArithError::KeyNotFound);
            }
            let part = std::sync::Arc::make_mut(fields)
                .fields
                .get_mut(field)
                .ok_or(ArithError::KeyNotFound)?;
            update(part, rest, value)
        }
        // The type checker allows only arrays, maps, and structs on a path.
        _ => {
            debug_assert!(false, "a place path through a value without parts");
            Err(ArithError::IndexOutOfBounds)
        }
    }
}
