//! Printing expressions within [`WIDTH`] columns.
//!
//! [`flat`] writes an expression on one line, if it has such a form. [`expr`]
//! uses it when the line fits, and otherwise breaks the outermost list, call,
//! or method chain, then does the same for each part. Which form is used is
//! decided from widths before anything is written, never by trying a layout
//! and undoing it, so the time does not explode with nesting.

use flux_diagnostics::Span;
use flux_syntax::{Expr, FieldInit, MatchArm, Stmt};

use crate::comments::{
    has_comment, misplace_before, position_after, take_comments, take_same_line, trimmed,
};
use crate::{
    format_stmt, format_stmt_inline, indent, match_pattern_fmt, stmt_span, type_name_fmt, LEVEL,
    SOURCE,
};

/// Lines are broken to fit in this many columns.
const WIDTH: usize = 100;
const INDENT: usize = 4;

fn level() -> usize {
    LEVEL.with(|l| l.get())
}

/// Runs `print` one indent level further in.
fn deeper(print: impl FnOnce()) {
    let base = level();
    LEVEL.with(|l| l.set(base + 1));
    print();
    LEVEL.with(|l| l.set(base));
}

/// Starts a line at the current level.
fn new_line(out: &mut String) {
    out.push('\n');
    indent(out, level());
}

fn width(text: &str) -> usize {
    text.chars().count()
}

/// The column that the next character of `out` goes to.
fn column(out: &str) -> usize {
    width(&out[out.rfind('\n').map_or(0, |n| n + 1)..])
}

/// Whether `text` fits at `column` with `tail` more columns after it. Only a
/// raw string has line breaks here; its middle lines cannot change.
fn fits(column: usize, text: &str, tail: usize) -> bool {
    match (text.split_once('\n'), text.rsplit_once('\n')) {
        (Some((first, _)), Some((_, last))) => {
            column + width(first) <= WIDTH && width(last) + tail <= WIDTH
        }
        _ => column + width(text) + tail <= WIDTH,
    }
}

/// Writes `e` at the end of `out`; `tail` columns follow it on its last line.
pub(crate) fn expr(e: &Expr, out: &mut String, tail: usize) {
    if !has_comment(trimmed(e.span())) {
        if let Some(text) = flat_text(e) {
            if fits(column(out), &text, tail) || !breakable(e) {
                out.push_str(&text);
                return;
            }
        }
    }
    match e {
        Expr::Array { elems, .. } => list(&ARRAY, &values(elems), start(e), end(e), out, tail),
        Expr::Tuple { elems, .. } => list(&TUPLE, &values(elems), start(e), end(e), out, tail),
        Expr::StructLit { name, fields, .. } => {
            out.push_str(&name.name);
            out.push(' ');
            list(&FIELDS, &inits(fields), name.span.end, end(e), out, tail);
        }
        Expr::Call { .. }
        | Expr::Field { .. }
        | Expr::Index { .. }
        | Expr::Try { .. }
        | Expr::With { .. } => chain(e, out, tail),
        Expr::Binary { .. } => binary(e, out, tail),
        Expr::Unary { op, expr, .. } => {
            out.push_str(unary_op(*op));
            operand(expr, PREC_UNARY, out, tail);
        }
        Expr::Paren { inner, .. } => {
            out.push('(');
            expr(inner, out, tail + 1);
            out.push(')');
        }
        Expr::MutArg { expr: place, .. } => {
            out.push_str("mut ");
            expr(place, out, tail);
        }
        Expr::Closure { params, body, .. } => {
            out.push_str(&closure_head(params));
            expr(body, out, tail);
        }
        Expr::Cast { expr, ty, .. } => {
            left_operand(expr, PREC_CAST, out, tail + 4 + width(ty));
            out.push_str(&format!(" as {ty}"));
        }
        Expr::If { .. } | Expr::Match { if_form: true, .. } => if_blocks(e, out),
        Expr::Match {
            scrutinee, arms, ..
        } => match_block(scrutinee, arms, out),
        Expr::InterpolatedString { parts, .. } => {
            out.push('"');
            for part in parts {
                match part {
                    flux_syntax::StringPart::Text(text) => out.push_str(&escape_text(text)),
                    flux_syntax::StringPart::Expr(value) => {
                        out.push('{');
                        // On the string's line, however long, if it can be.
                        match flat_text(value) {
                            Some(text) => out.push_str(&text),
                            None => expr(value, out, 0),
                        }
                        out.push('}');
                    }
                }
            }
            out.push('"');
        }
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::String { .. }
        | Expr::Ident { .. } => {
            out.push_str(&flat_text(e).unwrap_or_default());
        }
    }
}

fn start(e: &Expr) -> usize {
    e.span().start
}

fn end(e: &Expr) -> usize {
    trimmed(e.span()).end
}

// ---------------------------------------------------------------- one line

fn flat_text(e: &Expr) -> Option<String> {
    let mut out = String::new();
    flat(e, &mut out)?;
    Some(out)
}

/// Writes `e` on one line; `None` if a block inside it needs several.
fn flat(e: &Expr, out: &mut String) -> Option<()> {
    match e {
        Expr::Int { value, span } => {
            out.push_str(&literal_spelling(*span).unwrap_or_else(|| value.to_string()))
        }
        Expr::Float { value, span } => {
            out.push_str(&literal_spelling(*span).unwrap_or_else(|| {
                // Keep the `.`: `2.0` printed as `2` would turn a Float into an Int.
                let text = value.to_string();
                if text.contains('.') {
                    text
                } else {
                    format!("{text}.0")
                }
            }));
        }
        Expr::Bool { value, .. } => out.push_str(if *value { "true" } else { "false" }),
        Expr::String { value, span } => out.push_str(
            &raw_spelling(*span).unwrap_or_else(|| format!("\"{}\"", escape_text(value))),
        ),
        Expr::InterpolatedString { parts, .. } => {
            out.push('"');
            for part in parts {
                match part {
                    flux_syntax::StringPart::Text(text) => out.push_str(&escape_text(text)),
                    flux_syntax::StringPart::Expr(e) => {
                        out.push('{');
                        flat(e, out)?;
                        out.push('}');
                    }
                }
            }
            out.push('"');
        }
        Expr::Ident { name, .. } => out.push_str(name),
        Expr::Unary { op, expr, .. } => {
            out.push_str(unary_op(*op));
            flat_operand(expr, below(expr, PREC_UNARY), out)?;
        }
        Expr::Binary {
            op, left, right, ..
        } => {
            // The grammar's chains are left-associative: `a - (b - c)` keeps
            // its parentheses and `(a - b) - c` does not need them.
            let prec = expr_prec(e);
            flat_operand(left, left_below(left, prec), out)?;
            out.push_str(&format!(" {} ", binary_op(*op)));
            flat_operand(right, below(right, prec + 1), out)?;
        }
        Expr::Call { callee, args, .. } => {
            flat_operand(callee, left_below(callee, PREC_POSTFIX), out)?;
            flat_list(&CALL, &values(args), out)?;
        }
        Expr::Field { base, field, .. } => {
            flat_operand(base, left_below(base, PREC_POSTFIX), out)?;
            out.push('.');
            out.push_str(field);
        }
        Expr::Index { base, index, .. } => {
            flat_operand(base, left_below(base, PREC_POSTFIX), out)?;
            out.push('[');
            flat(index, out)?;
            out.push(']');
        }
        Expr::Try { expr, .. } => {
            flat_operand(expr, left_below(expr, PREC_POSTFIX), out)?;
            out.push('?');
        }
        Expr::With { base, fields, .. } => {
            flat_operand(base, left_below(base, PREC_POSTFIX), out)?;
            out.push_str(" with ");
            flat_list(&FIELDS, &inits(fields), out)?;
        }
        Expr::Paren { inner, .. } => flat_operand(inner, true, out)?,
        Expr::MutArg { expr, .. } => {
            out.push_str("mut ");
            flat(expr, out)?;
        }
        Expr::Tuple { elems, .. } => flat_list(&TUPLE, &values(elems), out)?,
        Expr::Array { elems, .. } => flat_list(&ARRAY, &values(elems), out)?,
        Expr::StructLit { name, fields, .. } => {
            out.push_str(&name.name);
            out.push(' ');
            flat_list(&FIELDS, &inits(fields), out)?;
        }
        Expr::Closure { params, body, .. } => {
            out.push_str(&closure_head(params));
            flat(body, out)?;
        }
        Expr::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            out.push_str("if ");
            flat(cond, out)?;
            out.push_str(" { ");
            flat(then_expr, out)?;
            out.push_str(" } else ");
            if matches!(**else_expr, Expr::If { .. }) {
                // `else if …`, not `else { if … }`.
                flat(else_expr, out)?;
            } else if matches!(**else_expr, Expr::Match { if_form: true, .. }) {
                return None;
            } else {
                out.push_str("{ ");
                flat(else_expr, out)?;
                out.push_str(" }");
            }
        }
        Expr::Match { if_form: true, .. } => return None,
        Expr::Match {
            scrutinee, arms, ..
        } => {
            if arms.iter().any(|a| !a.stmts.is_empty()) {
                return None;
            }
            out.push_str("match ");
            flat(scrutinee, out)?;
            out.push_str(" { ");
            for (i, arm) in arms.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&match_pattern_fmt(&arm.pattern));
                if let Some(guard) = &arm.guard {
                    out.push_str(" if ");
                    flat(guard, out)?;
                }
                out.push_str(" => ");
                match &arm.expr {
                    Some(value) => flat(value, out)?,
                    None => out.push_str("{}"),
                }
            }
            out.push_str(" }");
        }
        Expr::Cast { expr, ty, span } => match suffixed_literal(expr, *span) {
            // A suffixed literal (`120i8`, `-128i8`) is a cast over its own
            // text: keep it as written.
            Some(text) => out.push_str(&text),
            None => {
                flat_operand(expr, left_below(expr, PREC_CAST), out)?;
                out.push_str(&format!(" as {ty}"));
            }
        },
    }
    Some(())
}

fn flat_operand(e: &Expr, parens: bool, out: &mut String) -> Option<()> {
    if parens {
        out.push('(');
    }
    flat(e, out)?;
    if parens {
        out.push(')');
    }
    Some(())
}

fn flat_list(brackets: &Brackets, items: &[Item<'_>], out: &mut String) -> Option<()> {
    out.push_str(brackets.open);
    out.push_str(brackets.pad);
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        item.flat(out)?;
    }
    // `(x,)` stays as written, so that the error about it stays too.
    if brackets.tuple && items.len() == 1 {
        out.push(',');
    }
    out.push_str(brackets.pad);
    out.push_str(brackets.close);
    Some(())
}

// ------------------------------------------------------- widths, in advance

/// Whether [`expr`] has a form of `e` over several lines.
fn breakable(e: &Expr) -> bool {
    match e {
        Expr::Array { elems, .. } | Expr::Tuple { elems, .. } => !elems.is_empty(),
        Expr::StructLit { .. } | Expr::With { .. } | Expr::If { .. } | Expr::Match { .. } => true,
        Expr::Call { callee, args, .. } => {
            !args.is_empty() || matches!(**callee, Expr::Field { .. }) || breakable(callee)
        }
        Expr::Index { base, index, .. } => breakable(base) || breakable(index),
        Expr::Field { base: inner, .. }
        | Expr::Try { expr: inner, .. }
        | Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Paren { inner, .. }
        | Expr::MutArg { expr: inner, .. }
        | Expr::Closure { body: inner, .. } => breakable(inner),
        Expr::Binary { left, right, .. } => breakable(right) || breakable(left),
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::String { .. }
        | Expr::InterpolatedString { .. }
        | Expr::Ident { .. } => false,
    }
}

/// How much of `e` stays on the first line when the rest is broken off:
/// `f(` of a call, `|x| [` of a closure.
fn opening(e: &Expr) -> usize {
    let flat_width = |e: &Expr| flat_text(e).map_or(0, |text| width(&text));
    match e {
        _ if !breakable(e) => flat_width(e),
        Expr::Array { .. } | Expr::Tuple { .. } => 1,
        Expr::StructLit { name, .. } => width(&name.name) + 2,
        Expr::Call { callee, .. } if !breakable(callee) => flat_width(callee) + 1,
        Expr::Call { callee: inner, .. }
        | Expr::Field { base: inner, .. }
        | Expr::Index { base: inner, .. }
        | Expr::Try { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => opening(inner),
        Expr::With { base, .. } if breakable(base) => opening(base),
        Expr::With { base, .. } => flat_width(base) + 7,
        Expr::Unary { expr: inner, .. } | Expr::Paren { inner, .. } => 1 + opening(inner),
        Expr::MutArg { expr: inner, .. } => 4 + opening(inner),
        Expr::Closure { params, body, .. } => width(&closure_head(params)) + opening(body),
        Expr::Binary { left, .. } if breakable(left) => opening(left),
        Expr::Binary {
            op, left, right, ..
        } => flat_width(left) + width(binary_op(*op)) + 2 + opening(right),
        Expr::If { cond, .. } => flat_width(cond) + 5,
        Expr::Match { scrutinee, .. } => flat_width(scrutinee) + 8,
        _ => flat_width(e),
    }
}

// ------------------------------------------------------------------- lists

struct Brackets {
    open: &'static str,
    close: &'static str,
    /// Between the brackets and the items on one line.
    pad: &'static str,
    /// Call arguments, whose last one may stay on the line of the call.
    call: bool,
    tuple: bool,
}

const fn brackets(open: &'static str, close: &'static str, pad: &'static str) -> Brackets {
    Brackets {
        open,
        close,
        pad,
        call: false,
        tuple: false,
    }
}

const ARRAY: Brackets = brackets("[", "]", "");
const FIELDS: Brackets = brackets("{", "}", " ");
const TUPLE: Brackets = Brackets {
    tuple: true,
    ..brackets("(", ")", "")
};
const CALL: Brackets = Brackets {
    call: true,
    ..brackets("(", ")", "")
};

/// An element, an argument, or a field with its value.
struct Item<'a> {
    name: Option<&'a flux_syntax::Ident>,
    value: &'a Expr,
}

impl Item<'_> {
    fn start(&self) -> usize {
        self.name.map_or(start(self.value), |n| n.span.start)
    }

    fn flat(&self, out: &mut String) -> Option<()> {
        self.push_name(out);
        flat(self.value, out)
    }

    fn push_name(&self, out: &mut String) {
        if let Some(name) = self.name {
            out.push_str(&name.name);
            out.push_str(": ");
        }
    }

    /// Whether the item fits on a line of its own, one level in.
    fn fits_own_line(&self) -> bool {
        let mut text = String::new();
        self.flat(&mut text).is_some() && fits((level() + 1) * INDENT, &text, 1)
    }
}

fn values(items: &[Expr]) -> Vec<Item<'_>> {
    let item = |value| Item { name: None, value };
    items.iter().map(item).collect()
}

fn inits(fields: &[FieldInit]) -> Vec<Item<'_>> {
    let mut items = Vec::with_capacity(fields.len());
    for FieldInit { name, value, .. } in fields {
        let name = Some(name);
        items.push(Item { name, value });
    }
    items
}

/// `emit E(…)`: the arguments after the event's name, which ends at `from`.
pub(crate) fn arguments(args: &[Expr], from: usize, end: usize, out: &mut String) {
    list(&CALL, &values(args), from, end, out, 0);
}

/// Writes a bracketed list: on one line if it fits, else one item per line.
/// In the source its opening bracket is the first one after `from`, and the
/// list ends at `end`.
fn list(
    brackets: &Brackets,
    items: &[Item<'_>],
    from: usize,
    end: usize,
    out: &mut String,
    tail: usize,
) {
    // `emit E` has no brackets.
    let open = position_after(from, brackets.open).min(end);
    misplace_before(open);
    if !has_comment(open..end) {
        let mut text = String::new();
        if flat_list(brackets, items, &mut text).is_some() {
            // One long text gains nothing from a line of its own that it
            // does not fit on either.
            let in_vain = || match items {
                [only] => !breakable(only.value) && !only.fits_own_line(),
                _ => items.is_empty(),
            };
            if fits(column(out), &text, tail) || in_vain() {
                out.push_str(&text);
                return;
            }
        }
    }
    if brackets.call
        && only_comments_inside_last(items, open, end)
        && last_stays_on_line(items, column(out))
    {
        hug_last(brackets, items, out, tail);
        return;
    }
    out.push_str(brackets.open);
    let first = items.first().map_or(end, Item::start);
    if let Some(comment) = take_same_line(open, first) {
        out.push(' ');
        out.push_str(&comment);
    }
    deeper(|| {
        for (i, item) in items.iter().enumerate() {
            for comment in take_comments(item.start()) {
                new_line(out);
                out.push_str(&comment);
            }
            new_line(out);
            item.push_name(out);
            expr(item.value, out, 1);
            let item_end = self::end(item.value);
            misplace_before(item_end);
            out.push(',');
            let next = items.get(i + 1).map_or(end, Item::start);
            if let Some(comment) = take_same_line(item_end, next) {
                out.push(' ');
                out.push_str(&comment);
            }
        }
        for comment in take_comments(end) {
            new_line(out);
            out.push_str(&comment);
        }
    });
    new_line(out);
    out.push_str(brackets.close);
}

fn only_comments_inside_last(items: &[Item<'_>], open: usize, end: usize) -> bool {
    items.last().is_some_and(|last| {
        !has_comment(open..last.start()) && !has_comment(self::end(last.value)..end)
    })
}

/// Whether a call broken over lines keeps its last argument on its line, as
/// in `column([` and `xs.map(|x| match x {`. `column` is where `(` goes.
fn last_stays_on_line(items: &[Item<'_>], column: usize) -> bool {
    let Some((last, before)) = items.split_last() else {
        return false;
    };
    let mut text = String::from("(");
    for item in before {
        if has_block(item.value) || item.flat(&mut text).is_none() {
            return false;
        }
        text.push_str(", ");
    }
    let last = last.value;
    let own_line = !has_comment(trimmed(last.span())) && items[before.len()].fits_own_line();
    let list_alone = before.is_empty()
        && matches!(last, Expr::Array { elems, .. } if !elems.is_empty())
        || before.is_empty() && matches!(last, Expr::StructLit { .. });
    (list_alone || !own_line)
        && (before.is_empty() || has_block(last))
        && !ends_in_chain(last)
        && fits(column, &text, opening(last))
}

/// Forms that read well when they start on the line of a call.
fn has_block(e: &Expr) -> bool {
    match e {
        Expr::Array { elems, .. } => !elems.is_empty(),
        Expr::StructLit { .. } | Expr::Closure { .. } | Expr::If { .. } | Expr::Match { .. } => {
            true
        }
        _ => false,
    }
}

/// Whether `e` breaks before its method calls, which must not hang from the
/// middle of a line.
fn ends_in_chain(e: &Expr) -> bool {
    match e {
        Expr::Closure { body, .. } => ends_in_chain(body),
        _ => Chain::of(e).methods.len() > 1,
    }
}

fn hug_last(brackets: &Brackets, items: &[Item<'_>], out: &mut String, tail: usize) {
    out.push_str(brackets.open);
    for (i, item) in items.iter().enumerate() {
        if i + 1 < items.len() {
            // `last_stays_on_line` checked that it has a flat form.
            let _ = item.flat(out);
            out.push_str(", ");
        } else {
            expr(item.value, out, tail + 1);
        }
    }
    out.push_str(brackets.close);
}

// ------------------------------------------------------------ method chains

/// `root.field.method(…)?.method(…)`, taken apart.
struct Chain<'a> {
    root: &'a Expr,
    /// The calls, fields, indexes, `?`, and `with` after it; each contains
    /// those before it.
    steps: Vec<&'a Expr>,
    /// The steps that start a method call: a field called next.
    methods: Vec<usize>,
}

impl<'a> Chain<'a> {
    fn of(e: &'a Expr) -> Self {
        let mut root = e;
        let mut steps = Vec::new();
        while let Some(base) = step_base(root) {
            steps.push(root);
            root = base;
        }
        steps.reverse();
        let methods = (1..steps.len())
            .filter(|&i| {
                matches!(steps[i], Expr::Call { .. }) && matches!(steps[i - 1], Expr::Field { .. })
            })
            .map(|i| i - 1)
            .collect();
        Self {
            root,
            steps,
            methods,
        }
    }

    /// Where, in the source, what comes before step `i` ends.
    fn end_before(&self, i: usize) -> usize {
        end(if i == 0 { self.root } else { self.steps[i - 1] })
    }
}

fn step_base(e: &Expr) -> Option<&Expr> {
    match e {
        Expr::Call { callee: base, .. }
        | Expr::Field { base, .. }
        | Expr::Index { base, .. }
        | Expr::Try { expr: base, .. }
        | Expr::With { base, .. } => Some(base),
        _ => None,
    }
}

/// Writes one step of a chain without what it follows.
fn step(e: &Expr, out: &mut String, tail: usize) {
    match e {
        Expr::Call { callee, args, .. } => {
            list(&CALL, &values(args), end(callee), end(e), out, tail)
        }
        Expr::Field { field, .. } => {
            out.push('.');
            out.push_str(field);
        }
        Expr::Index { index, .. } => {
            out.push('[');
            expr(index, out, tail + 1);
            out.push(']');
        }
        Expr::Try { .. } => out.push('?'),
        Expr::With { base, fields, .. } => {
            out.push_str(" with ");
            list(&FIELDS, &inits(fields), end(base), end(e), out, tail);
        }
        _ => {}
    }
}

fn flat_step(e: &Expr) -> Option<String> {
    let mut out = String::new();
    match e {
        Expr::Call { args, .. } => flat_list(&CALL, &values(args), &mut out)?,
        Expr::Index { index, .. } => {
            out.push('[');
            flat(index, &mut out)?;
            out.push(']');
        }
        Expr::With { fields, .. } => {
            out.push_str(" with ");
            flat_list(&FIELDS, &inits(fields), &mut out)?;
        }
        _ => step(e, &mut out, 0),
    }
    Some(out)
}

/// The last step that has something to break.
fn last_breakable(steps: &[&Expr]) -> Option<usize> {
    steps.iter().rposition(|step| match step {
        Expr::Call { args, .. } => !args.is_empty(),
        Expr::With { .. } => true,
        Expr::Index { index, .. } => breakable(index),
        _ => false,
    })
}

/// Writes `root` (if given) and `steps`, breaking inside the last step that
/// can be broken.
fn chain_in_line(root: Option<&Expr>, steps: &[&Expr], out: &mut String, tail: usize) {
    let widths: Vec<usize> = steps
        .iter()
        .map(|s| flat_step(s).map_or(0, |text| width(&text)))
        .collect();
    let broken = last_breakable(steps);
    let after = |i: usize| widths[i..].iter().sum::<usize>() + tail;
    if let Some(root) = root {
        let tail = if broken.is_none() { after(0) } else { 0 };
        left_operand(root, PREC_POSTFIX, out, tail);
    }
    for (i, s) in steps.iter().enumerate() {
        let tail = if broken.is_none_or(|b| i >= b) {
            after(i + 1)
        } else {
            0
        };
        step(s, out, tail);
    }
}

fn chain(e: &Expr, out: &mut String, tail: usize) {
    let chain = Chain::of(e);
    let Chain {
        root,
        steps,
        methods,
    } = &chain;
    let Some(&first) = methods.first() else {
        chain_in_line(Some(root), steps, out, tail);
        return;
    };
    let dot = |i: usize| position_after(chain.end_before(i), ".");
    let commented = methods
        .iter()
        .any(|&i| has_comment(chain.end_before(i)..dot(i)));
    if !commented && chain_stays_in_line(&chain, first, end(e), out, tail) {
        return;
    }

    // One method call per line.
    chain_in_line(Some(root), &steps[..first], out, 0);
    deeper(|| {
        for (n, &i) in methods.iter().enumerate() {
            let before = chain.end_before(i);
            misplace_before(before);
            if let Some(comment) = take_same_line(before, dot(i)) {
                out.push(' ');
                out.push_str(&comment);
            }
            for comment in take_comments(dot(i)) {
                new_line(out);
                out.push_str(&comment);
            }
            new_line(out);
            let next = methods.get(n + 1).copied();
            let tail = if next.is_none() { tail } else { 0 };
            chain_in_line(None, &steps[i..next.unwrap_or(steps.len())], out, tail);
        }
    });
}

/// Writes the chain without a line per method call, if that reads better:
/// after a list that breaks (`]).gap(2)`), with a single method call, or
/// when the last call has a block that needs lines anyway.
fn chain_stays_in_line(
    chain: &Chain<'_>,
    first: usize,
    chain_end: usize,
    out: &mut String,
    tail: usize,
) -> bool {
    let Chain {
        root,
        steps,
        methods,
    } = chain;
    let head = if first == 0 { root } else { steps[first - 1] };
    let rest: Option<String> = steps[first..].iter().map(|s| flat_step(s)).collect();
    let rest = rest.filter(|_| !has_comment(end(head)..chain_end));
    let head_breaks = has_comment(trimmed(head.span()))
        || !flat_text(head).is_some_and(|text| fits(column(out), &text, 0));
    if let Some(rest) = rest {
        // The head's last line is its closing brackets.
        if head_breaks && breakable(head) && fits((level() + 1) * INDENT, &rest, tail) {
            chain_in_line(Some(root), &steps[..first], out, width(&rest) + tail);
            out.push_str(&rest);
            return true;
        }
    }
    let last = methods[methods.len() - 1];
    if methods.len() > 1 {
        // `xs.filter(f).map(|x| match x {`: only for a block that does not
        // fit on the method's own line either.
        let Some(Expr::Call { args, .. }) = steps.get(last + 1) else {
            return false;
        };
        let own_line: Option<String> = steps[last..].iter().map(|s| flat_step(s)).collect();
        let fits_own_line = !has_comment(chain.end_before(last)..chain_end)
            && own_line.is_some_and(|text| fits((level() + 1) * INDENT, &text, tail));
        if fits_own_line || !args.last().is_some_and(has_block) {
            return false;
        }
        let Some(before) = flat_text(steps[last]) else {
            return false;
        };
        if has_comment(root.span().start..chain.end_before(last))
            || !last_stays_on_line(&values(args), column(out) + width(&before))
        {
            return false;
        }
    } else if let Some(broken) = last_breakable(steps).filter(|&b| b > first) {
        // The part up to the bracket that breaks must fit.
        if let Some(before) = flat_text(steps[broken - 1]) {
            if !fits(column(out), &before, 1) {
                return false;
            }
        }
    }
    chain_in_line(Some(root), steps, out, tail);
    true
}

// ------------------------------------------------------- operands, operators

fn operand(e: &Expr, min: u8, out: &mut String, tail: usize) {
    in_parens(e, below(e, min), out, tail);
}

fn left_operand(e: &Expr, min: u8, out: &mut String, tail: usize) {
    in_parens(e, left_below(e, min), out, tail);
}

fn in_parens(e: &Expr, parens: bool, out: &mut String, tail: usize) {
    if parens {
        out.push('(');
        expr(e, out, tail + 1);
        out.push(')');
    } else {
        expr(e, out, tail);
    }
}

/// `a + b - c`: lines never break at the operators, only inside the last
/// operand, or inside one that is too long for a line of its own.
fn binary(e: &Expr, out: &mut String, tail: usize) {
    // The operands from right to left, each with the operator before it.
    let mut operands: Vec<(&'static str, &Expr, bool)> = Vec::new();
    let mut left_most = e;
    let mut parens = false;
    while let (
        Expr::Binary {
            op, left, right, ..
        },
        false,
    ) = (left_most, parens)
    {
        let prec = expr_prec(left_most);
        operands.push((binary_op(*op), right, below(right, prec + 1)));
        left_most = left;
        parens = left_below(left, prec);
    }
    operands.push(("", left_most, parens));
    operands.reverse();

    let texts: Option<Vec<String>> = operands
        .iter()
        .map(|&(op, e, parens)| {
            let mut text = String::new();
            if !op.is_empty() {
                text = format!(" {op} ");
            }
            flat_operand(e, parens, &mut text)?;
            Some(text)
        })
        .collect();
    let texts = texts.filter(|_| !has_comment(trimmed(e.span())));
    let push = |i: usize, out: &mut String, tail: usize| {
        let (op, e, parens) = operands[i];
        if !op.is_empty() {
            out.push_str(&format!(" {op} "));
        }
        in_parens(e, parens, out, tail);
    };
    let Some(texts) = texts else {
        // A block or a comment inside: each operand as it comes.
        for i in 0..operands.len() {
            push(i, out, if i + 1 == operands.len() { tail } else { 0 });
        }
        return;
    };
    let widths: Vec<usize> = texts.iter().map(|t| width(t)).collect();
    let mut before = column(out) + widths.iter().sum::<usize>();
    let mut after = tail;
    let mut chosen = None;
    for (i, &(op, e, parens)) in operands.iter().enumerate().rev() {
        before -= widths[i];
        let op = if op.is_empty() { 0 } else { width(op) + 2 };
        // A short operand in the middle reads worse in pieces than the long
        // line does.
        let worth_it = i + 1 == operands.len() || (level() + 1) * INDENT + widths[i] > WIDTH;
        if worth_it
            && breakable(e)
            && before + op + usize::from(parens) + opening(e) <= WIDTH
            && (level() + 1) * INDENT + after <= WIDTH
        {
            chosen = Some((i, after));
            break;
        }
        after += widths[i];
    }
    for (i, text) in texts.iter().enumerate() {
        match chosen {
            Some((chosen, after)) if chosen == i => push(i, out, after),
            _ => out.push_str(text),
        }
    }
}

// Binding strength, from the grammar's expression rules (weakest first).
const PREC_CLOSURE: u8 = 0;
const PREC_CAST: u8 = 11;
const PREC_UNARY: u8 = 12;
const PREC_POSTFIX: u8 = 13;
const PREC_PRIMARY: u8 = 14;

fn expr_prec(expr: &Expr) -> u8 {
    use flux_syntax::BinaryOp::*;
    match expr {
        Expr::Binary { op, .. } => match op {
            Or => 1,
            And => 2,
            Eq | Ne => 3,
            Lt | Le | Gt | Ge => 4,
            BitOr => 5,
            BitXor => 6,
            BitAnd => 7,
            Shl | Shr => 8,
            Add | Sub => 9,
            Mul | Div | Rem => 10,
        },
        // A negative literal prints like a unary minus.
        Expr::Int { value, .. } if *value < 0 => PREC_UNARY,
        Expr::Float { value, .. } if *value < 0.0 => PREC_UNARY,
        // A closure's body takes everything after it.
        Expr::Closure { .. } => PREC_CLOSURE,
        Expr::Cast { .. } => PREC_CAST,
        Expr::Unary { .. } => PREC_UNARY,
        Expr::Call { .. }
        | Expr::Field { .. }
        | Expr::Index { .. }
        | Expr::Try { .. }
        | Expr::With { .. } => PREC_POSTFIX,
        _ => PREC_PRIMARY,
    }
}

/// Whether `e` needs parentheses where the grammar takes at least `min`.
fn below(e: &Expr, min: u8) -> bool {
    expr_prec(e) < min
}

/// [`below`] for an operand something follows: an `if` or `match` there keeps
/// its parentheses, so a statement that starts with one stays an expression.
fn left_below(e: &Expr, min: u8) -> bool {
    matches!(e, Expr::If { .. } | Expr::Match { .. }) || below(e, min)
}

fn unary_op(op: flux_syntax::UnaryOp) -> &'static str {
    match op {
        flux_syntax::UnaryOp::Neg => "-",
        flux_syntax::UnaryOp::Not | flux_syntax::UnaryOp::BitNot => "!",
    }
}

fn binary_op(op: flux_syntax::BinaryOp) -> &'static str {
    use flux_syntax::BinaryOp::*;
    match op {
        Or => "||",
        And => "&&",
        Eq => "==",
        Ne => "!=",
        Lt => "<",
        Le => "<=",
        Gt => ">",
        Ge => ">=",
        Add => "+",
        Sub => "-",
        Mul => "*",
        Div => "/",
        Rem => "%",
        BitAnd => "&",
        BitOr => "|",
        BitXor => "^",
        Shl => "<<",
        Shr => ">>",
    }
}

fn closure_head(params: &[flux_syntax::ClosureParam]) -> String {
    let params: Vec<String> = params
        .iter()
        .map(|p| match &p.ty {
            Some(ty) => format!("{}: {}", p.name.name, type_name_fmt(ty)),
            None => p.name.name.clone(),
        })
        .collect();
    format!("|{}| ", params.join(", "))
}

// ------------------------------------------------------------ if and match

/// `{`, the statements and the value one level in, `}`.
fn block(stmts: &[Stmt], value: Option<&Expr>, out: &mut String) {
    out.push_str("{\n");
    deeper(|| {
        let level = level();
        for stmt in stmts {
            // Not into a block inside the statement.
            misplace_before(stmt_span(stmt).start);
            format_stmt(stmt, out, level);
            LEVEL.with(|l| l.set(level));
        }
        if let Some(value) = value {
            indent(out, level);
            expr(value, out, 0);
            out.push('\n');
        }
    });
    indent(out, level());
    out.push('}');
}

/// A value `if` chain with a block for each branch. A branch with statements
/// is parsed as a match on the condition with arms `true` and `_`.
fn if_blocks(e: &Expr, out: &mut String) {
    let is_if = |e: &Expr| matches!(e, Expr::If { .. } | Expr::Match { if_form: true, .. });
    let mut current = e;
    loop {
        let (cond, stmts, value, else_stmts, else_value): (_, &[Stmt], _, &[Stmt], _) =
            match current {
                Expr::If {
                    cond,
                    then_expr,
                    else_expr,
                    ..
                } => (cond, &[], Some(&**then_expr), &[], Some(&**else_expr)),
                Expr::Match {
                    scrutinee, arms, ..
                } => (
                    scrutinee,
                    &arms[0].stmts,
                    arms[0].expr.as_ref(),
                    &arms[1].stmts,
                    arms[1].expr.as_ref(),
                ),
                _ => return,
            };
        out.push_str("if ");
        expr(cond, out, 2);
        out.push(' ');
        block(stmts, value, out);
        out.push_str(" else ");
        match else_value {
            Some(next) if else_stmts.is_empty() && is_if(next) => current = next,
            _ => {
                block(else_stmts, else_value, out);
                return;
            }
        }
    }
}

/// `match` with an arm per line.
fn match_block(scrutinee: &Expr, arms: &[MatchArm], out: &mut String) {
    out.push_str("match ");
    expr(scrutinee, out, 2);
    out.push_str(" {");
    deeper(|| {
        for (i, arm) in arms.iter().enumerate() {
            new_line(out);
            out.push_str(&match_pattern_fmt(&arm.pattern));
            if let Some(guard) = &arm.guard {
                out.push_str(" if ");
                expr(guard, out, 3);
            }
            out.push_str(" => ");
            let comma = usize::from(i + 1 < arms.len());
            match (&arm.expr, arm.stmts.as_slice()) {
                (Some(value), []) => expr(value, out, comma),
                (None, [jump @ (Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_))]) => {
                    format_stmt_inline(jump, out, level())
                }
                // `=> emit E()`, `=> n += 1` stay on the arm's line when written
                // there; a block with that one statement stays a block.
                (None, [stmt @ (Stmt::Emit(_) | Stmt::Assign(_))]) if !written_as_block(arm) => {
                    format_stmt_inline(stmt, out, level())
                }
                (None, []) => out.push_str("{}"),
                (value, stmts) => block(stmts, value.as_ref(), out),
            }
            if comma > 0 {
                out.push(',');
            }
        }
    });
    new_line(out);
    out.push('}');
}

/// Whether the source writes `arm`'s body as a `{ … }` block.
fn written_as_block(arm: &MatchArm) -> bool {
    SOURCE.with(|s| {
        let source = s.borrow();
        source
            .get(arm.span.start..arm.span.end)
            .and_then(|text| text.split_once("=>"))
            .is_some_and(|(_, body)| body.trim_start().starts_with('{'))
    })
}

// ---------------------------------------------------------------- literals

/// Inverse of the lexer's string escapes, so formatting preserves the value.
fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            c => out.push(c),
        }
    }
    out
}

/// A raw string (`r"..."`, `r#"..."#`) as the source writes it.
fn raw_spelling(span: Span) -> Option<String> {
    SOURCE.with(|s| {
        let source = s.borrow();
        let text = source.get(span.start..span.end)?;
        let raw = text.starts_with("r\"") || text.starts_with("r#");
        raw.then(|| text.to_string())
    })
}

/// The text of a suffixed number literal, which the parser reads as a cast
/// spanning just the literal.
fn suffixed_literal(expr: &flux_syntax::Expr, span: Span) -> Option<String> {
    if expr.span() != span
        || !matches!(
            expr,
            flux_syntax::Expr::Int { .. } | flux_syntax::Expr::Float { .. }
        )
    {
        return None;
    }
    SOURCE.with(|s| {
        s.borrow()
            .get(span.start..span.end)
            .map(|t| t.trim().to_string())
    })
}

/// A numeric literal as the source spells it, without a type suffix.
fn literal_spelling(span: Span) -> Option<String> {
    SOURCE.with(|s| {
        let source = s.borrow();
        let text = source.get(span.start..span.end)?;
        let (digits, _) = flux_syntax::split_numeric_suffix(text);
        digits
            .starts_with(|c: char| c.is_ascii_digit())
            .then(|| digits.to_string())
    })
}

/// A suffixed literal parses as a cast, which a pattern cannot be written as.
pub(crate) fn literal_pattern_fmt(value: &flux_syntax::Expr) -> String {
    // A literal always has a flat form.
    let text = |e| flat_text(e).unwrap_or_default();
    if let flux_syntax::Expr::Cast { expr, ty, .. } = value {
        let suffix = match ty.as_str() {
            "Int8" => Some("i8"),
            "Int16" => Some("i16"),
            "Int32" => Some("i32"),
            "Int64" => Some("i64"),
            "UInt8" => Some("u8"),
            "UInt16" => Some("u16"),
            "UInt32" => Some("u32"),
            "UInt64" => Some("u64"),
            "Float32" => Some("f32"),
            "Float64" => Some("f64"),
            _ => None,
        };
        if let Some(suffix) = suffix {
            return format!("{}{suffix}", text(expr));
        }
    }
    text(value)
}
