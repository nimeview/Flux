//! Flux source formatter (v0.5).

mod comments;
mod expr;

use comments::{misplace_before, scan_comments, take_comments, take_same_line, trimmed};
use expr::{expr, literal_pattern_fmt};
use flux_diagnostics::{span_to_miette, DiagnosticBag, FluxError, SourceId, Span};
use flux_syntax::{parse_program, Item, Stmt};

/// Format Flux source. Returns formatted text, or diagnostics on parse failure.
///
/// Formatting never drops text: comments between top-level items (leading,
/// same-line trailing, and end-of-file) are kept in place, and so are
/// comments between the statements of a block, the members of an `impl` or
/// `live fn`, the items of a list, and the method calls of a chain (on their own line, or at the end of a line). A
/// comment elsewhere in an expression cannot be placed yet, so such input is
/// rejected and left unchanged.
pub fn format_source(input: &str) -> Result<String, DiagnosticBag> {
    // Formatting recurses over the tree; see `flux_syntax::COMPILER_STACK`.
    stacker::grow(flux_syntax::COMPILER_STACK, || {
        format_source_unbounded(input)
    })
}

fn format_source_unbounded(input: &str) -> Result<String, DiagnosticBag> {
    let mut diagnostics = DiagnosticBag::new();
    let Some(program) = parse_program(SourceId(0), input, &mut diagnostics) else {
        return Err(diagnostics);
    };
    SOURCE.with(|s| s.replace(input.to_string()));
    let all_comments = scan_comments(input);
    comments::set_all(all_comments.clone());
    let spans: Vec<std::ops::Range<usize>> = program
        .items
        .iter()
        .map(|item| trimmed(item_span(item)))
        .collect();
    let mut comments = all_comments.into_iter().peekable();
    let mut out = String::new();
    for (i, item) in program.items.iter().enumerate() {
        let span = spans[i].clone();
        if i > 0 {
            out.push('\n');
        }
        while let Some(c) = comments.next_if(|c| c.start < span.start) {
            out.push_str(&input[c.start..c.end]);
            out.push('\n');
            // Keep one blank line that separated the comment from what follows.
            let next = comments
                .peek()
                .map_or(span.start, |n| n.start.min(span.start));
            if input[c.end..next].matches('\n').count() > 1 {
                out.push('\n');
            }
        }
        // Comments inside the item go to the statements of its blocks.
        let mut inside = Vec::new();
        while let Some(c) = comments.next_if(|c| c.start < span.end) {
            inside.push(c);
        }
        comments::set_pending(inside);
        format_item(item, &mut out, 0);
        if let Some(c) = comments::unplaced() {
            let mut diagnostics = DiagnosticBag::new();
            diagnostics.push(FluxError::Parse {
                message: "fmt cannot preserve a comment inside an expression yet; \
                          move it between statements or list items; the file was left unchanged"
                    .into(),
                span: span_to_miette(Span::new(SourceId(0), c.start, c.end)),
                source_id: SourceId(0),
            });
            return Err(diagnostics);
        }
        let next_start = spans.get(i + 1).map_or(input.len(), |s| s.start);
        let line_end = input[span.end..]
            .find('\n')
            .map_or(input.len(), |n| span.end + n);
        if let Some(c) = comments.next_if(|c| c.start < line_end.min(next_start)) {
            // Same-line trailing comment: re-attach to the item's last line.
            if out.ends_with('\n') {
                out.pop();
            }
            out.push(' ');
            out.push_str(&input[c.start..c.end]);
            out.push('\n');
        }
    }
    let trailing: Vec<_> = comments.collect();
    if !trailing.is_empty() && !out.is_empty() {
        out.push('\n');
    }
    for c in trailing {
        out.push_str(&input[c.start..c.end]);
        out.push('\n');
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn item_span(item: &Item) -> Span {
    match item {
        Item::Import(d) => d.span,
        Item::TypeAlias(d) => d.span,
        Item::Struct(d) => d.span,
        Item::Enum(d) => d.span,
        Item::Trait(d) => d.span,
        Item::Impl(d) => d.span,
        Item::Event(d) => d.span,
        Item::Fn(d) => d.span,
        Item::Live(d) => d.span,
        Item::Extern(d) => d.span,
        Item::RFn(d) => d.span,
        Item::Derived(d) => d.span,
        Item::Const(d) => d.span,
        Item::Let(d) => d.span,
        Item::Watch(d) => d.span,
        Item::On(d) => d.span,
        Item::If(d) => d.span,
    }
}

fn pub_prefix(pub_: bool) -> &'static str {
    if pub_ {
        "pub "
    } else {
        ""
    }
}

fn indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("    ");
    }
}

fn format_item(item: &Item, out: &mut String, level: usize) {
    LEVEL.with(|l| l.set(level));
    match item {
        Item::Import(i) => {
            indent(out, level);
            let alias = i
                .alias
                .as_ref()
                .map(|a| format!(" as {a}"))
                .unwrap_or_default();
            if i.symbols.is_empty() {
                out.push_str(&format!("import {}{alias}\n", i.path));
            } else {
                out.push_str(&format!(
                    "import {}{alias} {{ {} }}\n",
                    i.path,
                    i.symbols.join(", ")
                ));
            }
        }
        Item::TypeAlias(t) => {
            indent(out, level);
            let prefix = if t.pub_ { "pub " } else { "" };
            out.push_str(&format!(
                "{prefix}type {} = {}\n",
                t.name.name,
                type_name_fmt(&t.ty)
            ));
        }
        Item::Const(c) => {
            indent(out, level);
            let prefix = if c.pub_ { "pub " } else { "" };
            let ty =
                c.ty.as_ref()
                    .map(|t| format!(": {}", type_name_fmt(t)))
                    .unwrap_or_default();
            out.push_str(&format!("{prefix}const {}{} = ", c.name.name, ty));
            expr(&c.value, out, 0);
            out.push('\n');
        }
        Item::Struct(s) => {
            indent(out, level);
            let prefix = pub_prefix(s.pub_);
            let params = if s.type_params.is_empty() {
                String::new()
            } else {
                format!("[{}]", s.type_params.join(", "))
            };
            out.push_str(&format!("{prefix}struct {}{} {{\n", s.name.name, params));
            // The grammar has no trailing comma after the last field.
            for (i, f) in s.fields.iter().enumerate() {
                indent(out, level + 1);
                let comma = if i + 1 < s.fields.len() { "," } else { "" };
                out.push_str(&format!(
                    "{}{}: {}{comma}\n",
                    pub_prefix(f.pub_),
                    f.name.name,
                    type_name_fmt(&f.ty)
                ));
            }
            indent(out, level);
            out.push_str("}\n");
        }
        Item::Enum(e) => {
            indent(out, level);
            let prefix = pub_prefix(e.pub_);
            let params = if e.type_params.is_empty() {
                String::new()
            } else {
                format!("[{}]", e.type_params.join(", "))
            };
            out.push_str(&format!("{prefix}enum {}{} {{\n", e.name.name, params));
            for (i, v) in e.variants.iter().enumerate() {
                indent(out, level + 1);
                let comma = if i + 1 < e.variants.len() { "," } else { "" };
                match &v.payload {
                    Some(flux_syntax::EnumPayload::Tuple(t)) => {
                        out.push_str(&format!("{}({}){comma}\n", v.name.name, type_name_fmt(t)));
                    }
                    Some(flux_syntax::EnumPayload::Struct(fields)) => {
                        let fs = fields
                            .iter()
                            .map(|(n, t)| format!("{}: {}", n.name, type_name_fmt(t)))
                            .collect::<Vec<_>>()
                            .join(", ");
                        out.push_str(&format!("{} {{ {fs} }}{comma}\n", v.name.name));
                    }
                    None => out.push_str(&format!("{}{comma}\n", v.name.name)),
                }
            }
            indent(out, level);
            out.push_str("}\n");
        }
        Item::Trait(t) => {
            indent(out, level);
            let prefix = pub_prefix(t.pub_);
            out.push_str(&format!("{prefix}trait {} {{\n", t.name.name));
            for m in &t.methods {
                indent(out, level + 1);
                let ret = m
                    .ret
                    .as_ref()
                    .map(|r| format!(" -> {}", type_name_fmt(r)))
                    .unwrap_or_default();
                let params = params_fmt(&m.params, m.mut_self);
                out.push_str(&format!("fn {}({}){};\n", m.name.name, params, ret));
            }
            indent(out, level);
            out.push_str("}\n");
        }
        Item::Impl(i) => {
            indent(out, level);
            let tparams = bounded_params_fmt(&i.type_params, &i.type_bounds);
            match &i.trait_name {
                Some(name) => out.push_str(&format!(
                    "impl{tparams} {} for {} {{\n",
                    name.name,
                    type_name_fmt(&i.target_type)
                )),
                None => out.push_str(&format!(
                    "impl{tparams} {} {{\n",
                    type_name_fmt(&i.target_type)
                )),
            }
            for (n, m) in i.methods.iter().enumerate() {
                let span = trimmed(m.span);
                let start = out.len();
                own_line_comments(span.start, out, level + 1);
                if n > 0 && out.len() > start {
                    // A blank line sets off a method with a comment.
                    out.insert(start, '\n');
                }
                format_fn_like(
                    false,
                    &m.name.name,
                    &bounded_params_fmt(&m.type_params, &m.type_bounds),
                    &m.params,
                    m.ret.as_ref(),
                    &m.body,
                    out,
                    level + 1,
                    Some(flux_syntax::FnKind::Plain),
                    m.mut_self,
                );
                misplace_before(span.end);
                let next = i.methods.get(n + 1).map_or(i.span.end, |m| m.span.start);
                end_of_line_comment(span.end, next, out);
            }
            own_line_comments(trimmed(i.span).end, out, level + 1);
            indent(out, level);
            out.push_str("}\n");
        }
        Item::Fn(f) => format_fn_like(
            f.pub_,
            &f.name.name,
            &bounded_params_fmt(&f.type_params, &f.type_bounds),
            &f.params,
            f.ret.as_ref(),
            &f.body,
            out,
            level,
            Some(f.kind),
            f.mut_self,
        ),
        Item::RFn(f) => format_fn_like(
            f.pub_,
            &f.name.name,
            &bounded_params_fmt(&f.type_params, &[]),
            &f.params,
            f.ret.as_ref(),
            &f.body,
            out,
            level,
            None,
            false,
        ),
        Item::Event(e) => {
            indent(out, level);
            let prefix = pub_prefix(e.pub_);
            let params = e
                .params
                .iter()
                .map(|p| format!("{}: {}", p.name.name, type_name_fmt(&p.ty)))
                .collect::<Vec<_>>()
                .join(", ");
            if params.is_empty() {
                out.push_str(&format!("{prefix}event {}\n", e.name.name));
            } else {
                out.push_str(&format!("{prefix}event {}({})\n", e.name.name, params));
            }
        }
        Item::Derived(d) => {
            indent(out, level);
            let prefix = pub_prefix(d.pub_);
            let ty =
                d.ty.as_ref()
                    .map(|t| format!(": {}", type_name_fmt(t)))
                    .unwrap_or_default();
            out.push_str(&format!(
                "{prefix}derived {}{} = ",
                let_pattern_fmt(&d.pattern),
                ty
            ));
            expr(&d.value, out, 0);
            out.push('\n');
        }
        Item::Let(l) => {
            indent(out, level);
            let prefix = pub_prefix(l.pub_);
            let ty =
                l.ty.as_ref()
                    .map(|t| format!(": {}", type_name_fmt(t)))
                    .unwrap_or_default();
            let mut_kw = if l.mutable { "mut " } else { "" };
            out.push_str(&format!(
                "{prefix}let {}{}{} = ",
                mut_kw,
                let_pattern_fmt(&l.pattern),
                ty
            ));
            expr(&l.value, out, 0);
            out.push('\n');
        }
        Item::Watch(w) => {
            indent(out, level);
            let target = watch_head(w);
            out.push_str(&format!("watch{target} {{\n"));
            format_block(&w.body, out, level + 1);
            indent(out, level);
            out.push_str("}\n");
        }
        Item::On(o) => {
            indent(out, level);
            out.push_str(&format!("on {}\n", on_head(o)));
            format_block(&o.body, out, level + 1);
            indent(out, level);
            out.push_str("}\n");
        }
        Item::If(i) => {
            indent(out, level);
            format_if_stmt(i, out, level);
            out.push('\n');
        }
        Item::Extern(e) => {
            indent(out, level);
            let ret = e
                .ret
                .as_ref()
                .map(|r| format!(" -> {}", type_name_fmt(r)))
                .unwrap_or_default();
            out.push_str(&format!(
                "{}extern fn {}({}){ret}\n",
                pub_prefix(e.pub_),
                e.name.name,
                params_fmt(&e.params, false)
            ));
        }
        Item::Live(l) => {
            indent(out, level);
            out.push_str(&format!(
                "{}live fn {}({}) {{\n",
                pub_prefix(l.pub_),
                l.name.name,
                params_fmt(&l.params, false)
            ));
            // A blank line sets off members with a body.
            let block = |item: &Item| matches!(item, Item::Fn(_) | Item::On(_) | Item::Watch(_));
            for (i, member) in l.items.iter().enumerate() {
                if i > 0 && (block(member) || block(&l.items[i - 1])) {
                    out.push('\n');
                }
                let span = trimmed(item_span(member));
                own_line_comments(span.start, out, level + 1);
                format_item(member, out, level + 1);
                misplace_before(span.end);
                let next = l.items.get(i + 1);
                let next = next.map_or(l.span.end, |m| item_span(m).start);
                end_of_line_comment(span.end, next, out);
            }
            own_line_comments(trimmed(l.span).end, out, level + 1);
            LEVEL.with(|lv| lv.set(level));
            indent(out, level);
            out.push_str("}\n");
        }
    }
}

/// `[T: Ord + Display, U]`, or nothing without parameters.
fn bounded_params_fmt(params: &[String], bounds: &[flux_syntax::TypeBound]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = params
        .iter()
        .map(|p| match bounds.iter().find(|b| &b.param == p) {
            Some(b) => {
                let traits: Vec<&str> = b.traits.iter().map(|t| t.name.as_str()).collect();
                format!("{p}: {}", traits.join(" + "))
            }
            None => p.clone(),
        })
        .collect();
    format!("[{}]", parts.join(", "))
}

/// `tparams` is already written, as [`bounded_params_fmt`] gives it.
#[allow(clippy::too_many_arguments)]
fn format_fn_like(
    pub_: bool,
    name: &str,
    tparams: &str,
    params: &[flux_syntax::Param],
    ret: Option<&flux_syntax::TypeName>,
    body: &flux_syntax::Block,
    out: &mut String,
    level: usize,
    kind: Option<flux_syntax::FnKind>,
    mut_self: bool,
) {
    indent(out, level);
    let prefix = pub_prefix(pub_);
    let kw = match kind {
        Some(flux_syntax::FnKind::Track) => "track fn",
        Some(flux_syntax::FnKind::Act) => "act fn",
        Some(flux_syntax::FnKind::Plain) => "fn",
        // `rfn` stays as written; `flux migrate` rewrites it.
        None => "rfn",
    };
    let ps = params_fmt(params, mut_self);
    let ret = ret
        .map(|r| format!(" -> {}", type_name_fmt(r)))
        .unwrap_or_default();
    out.push_str(&format!("{prefix}{kw} {name}{tparams}({ps}){ret} {{\n"));
    format_block(body, out, level + 1);
    indent(out, level);
    out.push_str("}\n");
}

fn format_block(block: &flux_syntax::Block, out: &mut String, level: usize) {
    for (i, stmt) in block.stmts.iter().enumerate() {
        let span = trimmed(stmt_span(stmt));
        own_line_comments(span.start, out, level);
        format_stmt(stmt, out, level);
        // A comment left inside the statement sits in an expression.
        misplace_before(span.end);
        let next = block
            .stmts
            .get(i + 1)
            .map_or(block.span.end, |n| stmt_span(n).start);
        end_of_line_comment(span.end, next, out);
    }
    // Comments after the last statement, before the closing brace.
    own_line_comments(block.span.end, out, level);
}

/// Writes the pending comments before `pos`, each on a line.
fn own_line_comments(pos: usize, out: &mut String, level: usize) {
    for c in take_comments(pos) {
        indent(out, level);
        out.push_str(&c);
        out.push('\n');
    }
}

/// Puts a comment on the source line of `end` back onto the last line of
/// `out`; what comes next starts at `next`.
fn end_of_line_comment(end: usize, next: usize, out: &mut String) {
    if let Some(c) = take_same_line(end, next) {
        if out.ends_with('\n') {
            out.pop();
        }
        out.push(' ');
        out.push_str(&c);
        out.push('\n');
    }
}

fn stmt_span(stmt: &Stmt) -> Span {
    match stmt {
        Stmt::Let(s) => s.span,
        Stmt::Assign(s) => s.span,
        Stmt::Emit(s) => s.span,
        Stmt::Return(s) => s.span,
        Stmt::Break(span) | Stmt::Continue(span) => *span,
        Stmt::Expr(e) => e.span(),
        Stmt::If(s) => s.span,
        Stmt::While(s) => s.span,
        Stmt::For(s) => s.span,
        Stmt::Watch(s) => s.span,
        Stmt::On(s) => s.span,
    }
}

thread_local! {
    /// Indent level of the line being printed, which the parts of a broken
    /// expression go one level further in from.
    static LEVEL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The text being formatted, for its comments and for literals written as
    /// `1_000` or `0xff`.
    static SOURCE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn format_stmt(stmt: &Stmt, out: &mut String, level: usize) {
    indent(out, level);
    format_stmt_inline(stmt, out, level);
    out.push('\n');
}

/// A statement from the current column on, without its line break; `level` is
/// that of its line.
fn format_stmt_inline(stmt: &Stmt, out: &mut String, level: usize) {
    LEVEL.with(|l| l.set(level));
    match stmt {
        Stmt::Let(l) => {
            let prefix = pub_prefix(l.pub_);
            let ty =
                l.ty.as_ref()
                    .map(|t| format!(": {}", type_name_fmt(t)))
                    .unwrap_or_default();
            let mut_kw = if l.mutable { "mut " } else { "" };
            out.push_str(&format!(
                "{prefix}let {}{}{} = ",
                mut_kw,
                let_pattern_fmt(&l.pattern),
                ty
            ));
            expr(&l.value, out, 0);
        }
        Stmt::Assign(a) => {
            out.push_str(&a.name.name);
            for step in &a.path {
                match step {
                    flux_syntax::PlaceStep::Index(i) => {
                        out.push('[');
                        expr(i, out, 1);
                        out.push(']');
                    }
                    flux_syntax::PlaceStep::Field(f) => {
                        out.push('.');
                        out.push_str(&f.name);
                    }
                }
            }
            let op = match a.op {
                Some(flux_syntax::BinaryOp::Add) => "+=",
                Some(flux_syntax::BinaryOp::Sub) => "-=",
                Some(flux_syntax::BinaryOp::Mul) => "*=",
                Some(flux_syntax::BinaryOp::Div) => "/=",
                Some(flux_syntax::BinaryOp::Rem) => "%=",
                _ => "=",
            };
            out.push_str(&format!(" {op} "));
            expr(&a.value, out, 0);
        }
        Stmt::Return(r) => {
            out.push_str("return");
            if let Some(value) = &r.value {
                out.push(' ');
                expr(value, out, 0);
            }
        }
        Stmt::Break(_) => {
            out.push_str("break");
        }
        Stmt::Continue(_) => {
            out.push_str("continue");
        }
        Stmt::Emit(e) => {
            let target: String = e.target.iter().map(|t| format!("{}.", t.name)).collect();
            out.push_str(&format!("emit {target}{}", e.event.name));
            let end = trimmed(e.span).end;
            expr::arguments(&e.args, e.event.span.end, end, out);
        }
        Stmt::Expr(e) => {
            expr(e, out, 0);
        }
        Stmt::If(i) => format_if_stmt(i, out, level),
        Stmt::While(w) => {
            out.push_str("while ");
            expr(&w.cond, out, 2);
            out.push_str(" {\n");
            format_block(&w.body, out, level + 1);
            indent(out, level);
            out.push('}');
        }
        Stmt::For(f) => {
            let head = match &f.pattern {
                Some(pattern) => let_pattern_fmt(pattern),
                None => f.name.name.clone(),
            };
            out.push_str(&format!("for {head} in "));
            expr(&f.iter, out, 2);
            out.push_str(" {\n");
            format_block(&f.body, out, level + 1);
            indent(out, level);
            out.push('}');
        }
        Stmt::Watch(w) => {
            let target = watch_head(w);
            out.push_str(&format!("watch{target} {{\n"));
            format_block(&w.body, out, level + 1);
            indent(out, level);
            out.push('}');
        }
        Stmt::On(o) => {
            out.push_str(&format!("on {}\n", on_head(o)));
            format_block(&o.body, out, level + 1);
            indent(out, level);
            out.push('}');
        }
    }
}

fn format_if_stmt(stmt: &flux_syntax::IfStmt, out: &mut String, level: usize) {
    let mut current = stmt;
    // Print the whole `if … else if … else …` chain, however long.
    loop {
        out.push_str("if ");
        LEVEL.with(|l| l.set(level));
        expr(&current.cond, out, 2);
        out.push_str(" {\n");
        format_block(&current.then_branch, out, level + 1);
        indent(out, level);
        match &current.else_branch {
            Some(flux_syntax::ElseBranch::If(next)) => {
                out.push_str("} else ");
                current = next;
            }
            Some(flux_syntax::ElseBranch::Block(b)) => {
                out.push_str("} else {\n");
                format_block(b, out, level + 1);
                indent(out, level);
                out.push('}');
                return;
            }
            None => {
                out.push('}');
                return;
            }
        }
    }
}

fn type_name_fmt(ty: &flux_syntax::TypeName) -> String {
    match ty {
        flux_syntax::TypeName::Simple { name, .. } => name.clone(),
        flux_syntax::TypeName::Tuple { elems, .. } => format!(
            "({})",
            elems
                .iter()
                .map(type_name_fmt)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        flux_syntax::TypeName::Generic { name, args, .. } => {
            format!(
                "{}[{}]",
                name,
                args.iter()
                    .map(type_name_fmt)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        flux_syntax::TypeName::Array { inner, .. } => format!("[{}]", type_name_fmt(inner)),
        flux_syntax::TypeName::Option { inner, .. } => {
            format!("Option[{}]", type_name_fmt(inner))
        }
        flux_syntax::TypeName::Result { ok, err, .. } => {
            format!("Result[{}, {}]", type_name_fmt(ok), type_name_fmt(err))
        }
        flux_syntax::TypeName::Function { params, ret, .. } => {
            let params = params
                .iter()
                .map(type_name_fmt)
                .collect::<Vec<_>>()
                .join(", ");
            match ret {
                Some(ret) => format!("fn({params}) -> {}", type_name_fmt(ret)),
                None => format!("fn({params})"),
            }
        }
    }
}

fn let_pattern_fmt(pattern: &flux_syntax::LetPattern) -> String {
    match pattern {
        flux_syntax::LetPattern::Ident(ident) => ident.name.clone(),
        flux_syntax::LetPattern::Tuple { elems, .. } => format!(
            "({})",
            elems
                .iter()
                .map(let_pattern_fmt)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        flux_syntax::LetPattern::Struct { name, fields, .. } => {
            let fs = fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} {{ {fs} }}", name.name)
        }
    }
}

fn match_pattern_fmt(pattern: &flux_syntax::MatchPattern) -> String {
    match pattern {
        flux_syntax::MatchPattern::Simple(v) => v.name.clone(),
        flux_syntax::MatchPattern::TupleValue { elems, .. } => format!(
            "({})",
            elems
                .iter()
                .map(match_pattern_fmt)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        flux_syntax::MatchPattern::Literal(value) => literal_pattern_fmt(value),
        flux_syntax::MatchPattern::Tuple {
            variant,
            nested: Some(inner),
            ..
        } => format!("{}({})", variant.name, match_pattern_fmt(inner)),
        flux_syntax::MatchPattern::Tuple {
            variant, bindings, ..
        } => {
            if bindings.is_empty() {
                variant.name.clone()
            } else {
                let bs = bindings
                    .iter()
                    .map(|b| b.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}({bs})", variant.name)
            }
        }
        flux_syntax::MatchPattern::Struct {
            variant, fields, ..
        } => {
            let fs = fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} {{ {fs} }}", variant.name)
        }
    }
}

/// ` total` or ` total(prev)` after `watch`; empty without a target.
fn watch_head(w: &flux_syntax::WatchStmt) -> String {
    match (&w.target, &w.prev) {
        (Some(t), Some(p)) => format!(" {}({})", t.name, p.name),
        (Some(t), None) => format!(" {}", t.name),
        _ => String::new(),
    }
}

/// What follows `on` up to the end of the line: `E {`, `Move(x, y) {`, or
/// the older `E { n ->`, which keeps its spelling so that formatting never
/// changes what a file means (`flux migrate` rewrites it).
fn on_head(o: &flux_syntax::OnStmt) -> String {
    if let Some((name, _)) = &o.arrow {
        return format!("{} {{ {} ->", o.event.name, name.name);
    }
    if o.params.is_empty() {
        return format!("{} {{", o.event.name);
    }
    let names: Vec<&str> = o.params.iter().map(|p| p.name.as_str()).collect();
    format!("{}({}) {{", o.event.name, names.join(", "))
}

/// A parameter list; a method's receiver prints as `self` or `mut self`.
fn params_fmt(params: &[flux_syntax::Param], mut_self: bool) -> String {
    params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let receiver = i == 0
                && p.name.name == "self"
                && matches!(&p.ty, flux_syntax::TypeName::Simple { name, .. } if name == "Self");
            match (receiver, mut_self) {
                (true, true) => "mut self".to_string(),
                (true, false) => "self".to_string(),
                _ => format!(
                    "{}{}: {}",
                    if p.mutable { "mut " } else { "" },
                    p.name.name,
                    type_name_fmt(&p.ty)
                ),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}
