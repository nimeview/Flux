//! Shared compile-and-inspect pipeline used by both the legacy JSON diagnostics
//! command (`flux lsp <file>`) and the stdio language server.

use std::collections::HashMap;
use std::path::Path;

use flux_diagnostics::{SourceFile, SourceId, Span};

pub use crate::position::position_to_offset;
use crate::position::{byte_range_to_lsp, LineIndex};
use flux_driver::analyze_document_with as driver_analyze;
use flux_hir::{
    rename_spans, symbol_at_offset, HirItem, HirProgram, ReferenceIndex, SymbolId, SymbolKind,
};
use flux_types::{Type, TypeCheckContext, TypedProgram};

/// Severity for a ranged diagnostic (maps to LSP `DiagnosticSeverity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticLevel {
    Error,
    Warning,
}

/// A diagnostic with a precise start/end range, ready to convert to LSP types.
/// Lines and columns are 1-based; columns count UTF-16 code units.
#[derive(Debug, Clone)]
pub struct RangedDiagnostic {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub message: String,
    pub code: String,
    pub level: DiagnosticLevel,
    /// File the range is in; `None` means the analyzed document itself.
    pub path: Option<String>,
    /// The edit that resolves the warning, if it has one.
    pub fix: Option<RangedFix>,
}

/// A text edit offered as a quick fix. Lines and columns are as in
/// [`RangedDiagnostic`]; the range may differ from the diagnostic's.
#[derive(Debug, Clone)]
pub struct RangedFix {
    pub title: String,
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub replacement: String,
}

/// Definition site for a symbol, keyed by file path and source span.
#[derive(Debug, Clone)]
pub struct SymbolLocation {
    pub path: String,
    pub span: Span,
}

/// Index of symbol definitions for go-to-definition.
#[derive(Debug, Clone, Default)]
pub struct SymbolIndex {
    /// Bare name → definition (module-level symbols and re-exports).
    pub by_name: HashMap<String, SymbolLocation>,
    /// `(module_alias, export_name)` → definition for qualified imports.
    pub qualified: HashMap<(String, String), SymbolLocation>,
    /// Symbol id → definition for impl methods and mangled imports.
    pub by_id: HashMap<SymbolId, SymbolLocation>,
}

/// Result of compiling a single document (following its imports on disk, if any).
#[derive(Clone, Debug)]
pub struct DocAnalysis {
    pub diagnostics: Vec<RangedDiagnostic>,
    pub hir: Option<HirProgram>,
    pub typed: Option<TypedProgram>,
    pub source_paths: HashMap<SourceId, String>,
    /// The text analyzed for each module, which may be an unsaved buffer.
    pub sources: Vec<flux_diagnostics::SourceFile>,
    pub symbols: SymbolIndex,
    pub references: Option<ReferenceIndex>,
}

/// Analyze a document's contents. `path` is used to resolve `import` statements
/// against sibling files on disk; when `None` (or when resolution fails), falls
/// back to treating `contents` as a standalone single-file program.
pub fn analyze_document(path: Option<&Path>, contents: &str) -> DocAnalysis {
    analyze_document_with(path, contents, HashMap::new())
}

/// Like [`analyze_document`], reading imports from `overlay` (canonical path
/// to contents) when it has them: the editor's other open buffers.
pub fn analyze_document_with(
    path: Option<&Path>,
    contents: &str,
    overlay: HashMap<std::path::PathBuf, String>,
) -> DocAnalysis {
    let analyzed = driver_analyze(path, contents, overlay);
    let fallback_path = path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<buffer>".to_string());
    let hir = analyzed.hir.as_ref();
    let symbols = hir
        .map(|h| build_symbol_index(h, &analyzed.source_paths, &fallback_path))
        .unwrap_or_default();
    // Method calls resolve during type checking: `x.m(…)` is a use of `m`.
    let method_calls: HashMap<flux_diagnostics::Span, flux_hir::SymbolId> = analyzed
        .typed
        .as_ref()
        .map(|t| {
            t.method_calls
                .iter()
                .map(|((_, at), id)| (*at, *id))
                .collect()
        })
        .unwrap_or_default();
    let references = hir.map(|h| flux_hir::build_reference_index_with_methods(h, &method_calls));
    DocAnalysis {
        diagnostics: to_ranged(&analyzed.diagnostics, contents, &analyzed.sources),
        sources: analyzed.sources,
        hir: analyzed.hir,
        typed: analyzed.typed,
        source_paths: analyzed.source_paths,
        symbols,
        references,
    }
}

/// Build a symbol index from a lowered HIR program and multi-file source paths.
pub fn build_symbol_index(
    hir: &HirProgram,
    source_paths: &HashMap<SourceId, String>,
    fallback_path: &str,
) -> SymbolIndex {
    let mut index = SymbolIndex::default();

    for item in &hir.items {
        if let Some((id, span)) = item_symbol(item) {
            if let Some(loc) = location_for_span(source_paths, span, fallback_path) {
                index.by_id.insert(id, loc.clone());
                if let Some(name) = hir.names.get(&id) {
                    if !name.starts_with("__") {
                        index.by_name.insert(name.clone(), loc);
                    } else if let Some(bare) = demangle_mod_name(name) {
                        // Another module's name: the one the root file
                        // imports wins over a same-named one it does not.
                        let imported = hir.root_types.get(&bare) == Some(name);
                        if imported || !index.by_name.contains_key(&bare) {
                            index.by_name.insert(bare, loc);
                        }
                    }
                }
            }
        }
    }

    for ((alias, export), id) in &hir.qualified_symbols {
        if let Some(loc) = index.by_id.get(id).cloned() {
            index.qualified.insert((alias.clone(), export.clone()), loc);
        }
    }

    index
}

fn item_symbol(item: &HirItem) -> Option<(SymbolId, Span)> {
    match item {
        HirItem::Binding(b) => Some((b.name, b.span)),
        HirItem::Fn(f) => Some((f.name, f.span)),
        HirItem::Event(e) => Some((e.name, e.span)),
        HirItem::Struct(s) => Some((s.name, s.span)),
        HirItem::Enum(e) => Some((e.name, e.span)),
        HirItem::Trait(t) => Some((t.name, t.span)),
        _ => None,
    }
}

fn demangle_mod_name(mangled: &str) -> Option<String> {
    let rest = mangled.strip_prefix("__mod_")?;
    rest.rsplit_once("__").map(|(_, name)| name.to_string())
}

fn location_for_span(
    source_paths: &HashMap<SourceId, String>,
    span: Span,
    fallback_path: &str,
) -> Option<SymbolLocation> {
    let path = source_paths
        .get(&span.source)
        .cloned()
        .unwrap_or_else(|| fallback_path.to_string());
    Some(SymbolLocation { path, span })
}

/// Resolve go-to-definition for a cursor position in `contents`.
pub fn definition_at_position(
    analysis: &DocAnalysis,
    contents: &str,
    line: u32,
    character: u32,
) -> Option<SymbolLocation> {
    let offset = position_to_offset(contents, line, character);
    let word = word_at_offset(contents, offset)?;

    if let Some((alias, member)) = qualified_member_before_dot(contents, offset) {
        return analysis
            .symbols
            .qualified
            .get(&(alias.to_string(), member.to_string()))
            .cloned()
            .or_else(|| analysis.symbols.by_name.get(member).cloned());
    }

    if let Some(id) = live_member_at(analysis, contents, offset, word) {
        let symbol = analysis.hir.as_ref()?.symbols.get(&id)?;
        return location_for_span(&analysis.source_paths, symbol.span, "<buffer>");
    }
    if dot_member_access(contents, offset) {
        return member_definition(analysis, contents, offset, word);
    }

    // `other::Point`: that module's type, as the root file imports it.
    if let Some(location) = qualified_type_definition(analysis, contents, offset, word) {
        return Some(location);
    }

    // The symbol the name resolves to where it stands, so that a local
    // shadowing a module item leads to the local.
    let resolved = (|| {
        let hir = analysis.hir.as_ref()?;
        let index = analysis.references.as_ref()?;
        let id = symbol_at_offset(hir, index, buffer_source_id(analysis)?, offset)?;
        let symbol = hir.symbols.get(&id)?;
        if symbol.kind == SymbolKind::Builtin || symbol.span == Span::DUMMY {
            return None;
        }
        location_for_span(&analysis.source_paths, symbol.span, "<buffer>")
    })();
    resolved.or_else(|| analysis.symbols.by_name.get(word).cloned())
}

/// The definition of `word` written as `alias::word` for an imported type.
fn qualified_type_definition(
    analysis: &DocAnalysis,
    contents: &str,
    offset: usize,
    word: &str,
) -> Option<SymbolLocation> {
    let hir = analysis.hir.as_ref()?;
    let offset = offset.min(contents.len());
    let start = contents[..offset]
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let alias_end = contents[..start].strip_suffix("::")?;
    let alias_start = alias_end
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let alias = &alias_end[alias_start..];
    let internal = hir
        .root_qualified_types
        .get(&(alias.to_string(), word.to_string()))?;
    let id = hir
        .names
        .iter()
        .find(|(_, name)| *name == internal)
        .map(|(id, _)| *id)?;
    analysis.symbols.by_id.get(&id).cloned()
}

fn dot_member_access(contents: &str, offset: usize) -> bool {
    let before = contents[..offset.min(contents.len())].trim_end();
    if before.ends_with('.') {
        return true;
    }
    // Cursor may be sitting on the `.` character.
    if offset < contents.len() && contents.as_bytes()[offset] == b'.' {
        let prefix = contents[..offset].trim_end();
        return !prefix.is_empty();
    }
    false
}

fn qualified_member_before_dot(contents: &str, offset: usize) -> Option<(&str, &str)> {
    let before = contents[..offset.min(contents.len())].trim_end();
    let before = before.strip_suffix('.')?.trim_end();
    let alias_end = before.len();
    let alias_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !is_ident(*c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let alias = &before[alias_start..alias_end];
    if alias.is_empty() || !alias.chars().all(is_ident) {
        return None;
    }
    let member = word_at_offset(contents, offset)?;
    Some((alias, member))
}

fn member_definition(
    analysis: &DocAnalysis,
    contents: &str,
    offset: usize,
    member: &str,
) -> Option<SymbolLocation> {
    // `a.n`, `emit a.Inc(…)`: a member of the instance's component.
    if let Some(id) = live_member_at(analysis, contents, offset, member) {
        let symbol = analysis.hir.as_ref()?.symbols.get(&id)?;
        return location_for_span(&analysis.source_paths, symbol.span, "<buffer>");
    }
    let hir = analysis.hir.as_ref()?;
    let typed = analysis.typed.as_ref()?;
    let receiver = receiver_expr_before_dot(contents, offset)?;
    let receiver_ty = type_of_receiver(receiver, hir, typed)?;
    let ctx = TypeCheckContext::from_program(hir);
    let inner = ctx.instance_of(&unwrap_type(&receiver_ty));

    if let Type::Struct { ref name, .. } = inner {
        if let Type::Struct { fields, .. } = ctx.instance_of(&inner) {
            if fields.iter().any(|(f, _)| f == member) {
                return analysis.symbols.by_name.get(name).cloned();
            }
        }
        return None;
    }

    let type_tag = inner.display();
    let fn_id = ctx.trait_impl(&type_tag, member)?;
    analysis.symbols.by_id.get(&fn_id).cloned()
}

/// The member `member` of the component whose instance is the receiver of
/// the `.` before the word at `offset` (`a.n`, `a.reset`, `emit a.Inc`).
pub fn live_member_at(
    analysis: &DocAnalysis,
    contents: &str,
    offset: usize,
    member: &str,
) -> Option<flux_hir::SymbolId> {
    let hir = analysis.hir.as_ref()?;
    let offset = offset.min(contents.len());
    let start = contents[..offset]
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let dot = contents[..start].strip_suffix('.')?.len();
    let Type::Live(name) = unwrap_type(&receiver_type_at(analysis, contents, dot)?) else {
        return None;
    };
    let template = hir.templates.iter().find(|t| t.name == name)?;
    template
        .members
        .iter()
        .find(|(n, _, _)| n == member)
        .map(|(_, id, _)| *id)
}

/// The members of a component's instance that code outside it may use.
fn live_completions(hir: &HirProgram, typed: &TypedProgram, name: &str) -> Vec<MemberCompletion> {
    let Some(template) = hir.templates.iter().find(|t| t.name == name) else {
        return Vec::new();
    };
    template
        .members
        .iter()
        .filter(|(_, _, public)| *public)
        .map(|(member, id, _)| {
            let ty = typed.types.get(id);
            let kind = match ty {
                Some(Type::Func { .. }) => MemberKind::Method,
                _ => MemberKind::Field,
            };
            let detail = ty.map(|t| match t {
                Type::Event(_) => format!("event: emit x.{member}(…)"),
                other => describe_type(&unwrap_type(other)),
            });
            MemberCompletion {
                label: member.clone(),
                detail,
                kind,
            }
        })
        .collect()
}

/// Member completion items after `.` from struct fields and trait impl methods.
/// `analyze` checks the document with its unfinished line left out, for when
/// `analysis` has no types because of that line.
pub fn member_completions(
    analysis: &DocAnalysis,
    contents: &str,
    line: u32,
    character: u32,
    analyze: impl FnOnce(&str) -> DocAnalysis,
) -> Vec<MemberCompletion> {
    let offset = position_to_offset(contents, line, character);
    if !dot_member_access(contents, offset) {
        return Vec::new();
    }

    let patched = patch_incomplete_member_access(contents, offset);
    let fresh = if analysis.typed.is_none() && patched != contents {
        Some(analyze(&patched))
    } else {
        None
    };
    let analysis = fresh.as_ref().unwrap_or(analysis);

    let Some(hir) = analysis.hir.as_ref() else {
        return Vec::new();
    };
    let Some(typed) = analysis.typed.as_ref() else {
        return Vec::new();
    };

    let Some(receiver) = receiver_expr_before_dot(contents, offset)
        .or_else(|| receiver_expr_before_dot(&patched, offset))
    else {
        return Vec::new();
    };
    let Some(receiver_ty) = type_of_receiver(receiver, hir, typed) else {
        return Vec::new();
    };
    let ctx = TypeCheckContext::from_program(hir);
    let inner = ctx.instance_of(&unwrap_type(&receiver_ty));
    if let Type::Live(name) = &inner {
        return live_completions(hir, typed, name);
    }
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if let Type::Struct { name, .. } = &inner {
        let fields = match ctx.instance_of(&inner) {
            Type::Struct { fields, .. } => fields,
            _ => Vec::new(),
        };
        // Another module's private fields are not offered.
        let here = buffer_source_id(analysis);
        for (field, ty) in fields {
            if here.is_some_and(|at| ctx.field_hidden(name, &field, at)) {
                continue;
            }
            if seen.insert(field.clone()) {
                items.push(MemberCompletion {
                    label: field.clone(),
                    detail: Some(ty.display()),
                    kind: MemberKind::Field,
                });
            }
        }
    }

    let type_tag = flux_types::trait_dispatch_tag(&inner);
    for ((tag, method), sym_id) in &hir.trait_impls {
        if tag != &type_tag || !seen.insert(method.clone()) {
            continue;
        }
        let detail = typed.types.get(sym_id).map(describe_type);
        items.push(MemberCompletion {
            label: method.clone(),
            detail,
            kind: MemberKind::Method,
        });
    }

    // The library's methods for this kind of value.
    use flux_std::methods::{library_method, LIBRARY_METHOD_NAMES};
    let receiver = library_receiver(&inner);
    for name in LIBRARY_METHOD_NAMES {
        if let Some((_, changes)) = library_method(receiver, name) {
            if seen.insert(name.to_string()) {
                items.push(MemberCompletion {
                    label: name.to_string(),
                    detail: Some(if changes {
                        "library method; changes the value".to_string()
                    } else {
                        "library method".to_string()
                    }),
                    kind: MemberKind::Method,
                });
            }
        }
    }

    let _ = ctx;
    items
}

/// What kind of library value `ty` is, for its methods.
fn library_receiver(ty: &Type) -> flux_std::methods::Receiver {
    use flux_std::methods::Receiver;
    match ty {
        Type::String => Receiver::String,
        Type::Array(_) => Receiver::Array,
        Type::Map { .. } => Receiver::Map,
        Type::Option(_) => Receiver::Option,
        Type::Result { .. } => Receiver::Result,
        Type::Bytes => Receiver::Bytes,
        t if t.is_integer() || t.is_float() => Receiver::Number,
        _ => Receiver::Other,
    }
}

/// The signature and documentation of the library method `method` called
/// on the receiver before the `.` at byte `dot`, unless the program gives
/// the receiver's type its own method of that name.
pub fn library_method_doc(
    analysis: &DocAnalysis,
    contents: &str,
    dot: usize,
    method: &str,
) -> Option<(&'static str, &'static str)> {
    let hir = analysis.hir.as_ref()?;
    let inner = unwrap_type(&receiver_type_at(analysis, contents, dot)?);
    let tag = flux_types::trait_dispatch_tag(&inner);
    if hir.trait_impls.contains_key(&(tag, method.to_string())) {
        return None;
    }
    crate::method_docs::method_doc(library_receiver(&inner), method)
}

/// The type of the receiver before the `.` at byte `dot`: a string literal,
/// or a name followed by fields (`p.items`), the name found by position.
/// `None` for anything else (a call, a parenthesized expression), rather
/// than a guess.
fn receiver_type_at(analysis: &DocAnalysis, contents: &str, dot: usize) -> Option<Type> {
    let before = contents.get(..dot)?.trim_end();
    if before.ends_with('"') {
        return Some(Type::String);
    }
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '.'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let chain = &before[start..];
    let mut parts = chain.split('.');
    let root = parts.next().filter(|r| !r.is_empty())?;
    if root.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let hir = analysis.hir.as_ref()?;
    let typed = analysis.typed.as_ref()?;
    let index = analysis.references.as_ref()?;
    let source_id = buffer_source_id(analysis)?;
    let id = symbol_at_offset(hir, index, source_id, start)?;
    let mut ty = typed
        .types
        .get(&id)
        .or_else(|| typed.local_types.get(&id))?
        .clone();
    let ctx = TypeCheckContext::from_program(hir);
    for field in parts {
        let inner = unwrap_type(&ty);
        let inner = ctx.instance_of(&inner);
        ty = match inner {
            Type::Struct { fields, .. } => fields.into_iter().find(|(n, _)| n == field)?.1,
            Type::Tuple(elems) => elems.get(field.parse::<usize>().ok()?)?.clone(),
            _ => return None,
        };
    }
    Some(ty)
}

#[derive(Debug, Clone)]
pub struct MemberCompletion {
    pub label: String,
    pub detail: Option<String>,
    pub kind: MemberKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    Field,
    Method,
}

fn patch_incomplete_member_access(contents: &str, offset: usize) -> String {
    let Some(_receiver) = receiver_expr_before_dot(contents, offset) else {
        return contents.to_string();
    };
    let lines: Vec<&str> = contents.lines().collect();
    let mut line_idx = 0usize;
    let mut pos = 0usize;
    for (i, line) in lines.iter().enumerate() {
        let next = pos + line.len() + 1;
        if offset < next {
            line_idx = i;
            break;
        }
        pos = next;
    }
    let mut out = lines[..line_idx].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    // Parses at the top level and inside a function alike.
    out.push_str("let __flux_sink = 0");
    if line_idx + 1 < lines.len() {
        out.push('\n');
        out.push_str(&lines[line_idx + 1..].join("\n"));
    }
    out.push('\n');
    out
}

fn receiver_expr_before_dot(contents: &str, offset: usize) -> Option<&str> {
    let mut end = offset.min(contents.len());
    if end < contents.len() && contents.as_bytes()[end] == b'.' {
        end += 1;
    }
    let before = contents[..end].trim_end();
    let before = before.strip_suffix('.')?.trim_end();
    if before.is_empty() {
        return None;
    }
    if before.ends_with(')') {
        let open = before.rfind('(')?;
        return Some(&before[open..]);
    }
    let end = before.len();
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !is_ident(*c) && *c != '.')
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    Some(before[start..end].trim())
}

fn type_of_receiver(receiver: &str, hir: &HirProgram, typed: &TypedProgram) -> Option<Type> {
    if receiver.starts_with('(') {
        return Some(Type::Int);
    }
    let name = receiver.rsplit('.').next()?;
    let sym = hir
        .names
        .iter()
        .filter(|(_, n)| n.as_str() == name)
        .map(|(id, _)| *id)
        .find(|id| typed.types.contains_key(id) || typed.local_types.contains_key(id))?;
    // A module item, or a local or parameter.
    typed
        .types
        .get(&sym)
        .or_else(|| typed.local_types.get(&sym))
        .cloned()
}

fn unwrap_type(ty: &Type) -> Type {
    match ty {
        Type::Cell(inner) | Type::Read(inner) => *inner.clone(),
        other => other.clone(),
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Convert a [`SymbolLocation`] span to 0-based LSP line/column range.
pub fn span_to_lsp_range(
    contents: &str,
    span: &Span,
    analysis: &DocAnalysis,
) -> Option<(u32, u32, u32, u32)> {
    // The analyzed document is SourceId 0; use its (possibly unsaved) buffer.
    let text = if span.source == SourceId(0) {
        contents
    } else {
        // A module's own text, or the buffer for the document itself.
        analysis
            .sources
            .iter()
            .find(|source| source.id == span.source)
            .map_or(contents, |source| source.contents.as_str())
    };
    Some(byte_range_to_lsp(text, span.start, span.end))
}

/// A friendly, one-line description of `symbol`'s type for hover text.
pub fn describe_type(ty: &Type) -> String {
    match ty {
        Type::Cell(inner) => format!("source {}", inner.display()),
        Type::Read(inner) => format!("derived {}", inner.display()),
        Type::Event(values) if values.is_empty() => "event".to_string(),
        Type::Event(values) => {
            let values: Vec<String> = values.iter().map(Type::display).collect();
            format!("event({})", values.join(", "))
        }
        Type::Func { params, ret } => {
            let ps = params
                .iter()
                .map(Type::display)
                .collect::<Vec<_>>()
                .join(", ");
            format!("fn({ps}) -> {}", ret.display())
        }
        other => other.display(),
    }
}

/// Looks up a symbol by name in the HIR's name table and returns its hover text,
/// preferring module-level items so a binding's own name resolves to itself
/// rather than to an unrelated inner local that happens to share the name.
pub fn hover_for_name(
    hir: &HirProgram,
    typed: Option<&TypedProgram>,
    word: &str,
) -> Option<String> {
    let module_level: std::collections::HashSet<&str> = hir
        .items
        .iter()
        .filter_map(|item| match item {
            HirItem::Binding(b) => hir.names.get(&b.name).map(String::as_str),
            HirItem::Fn(f) => hir.names.get(&f.name).map(String::as_str),
            HirItem::Event(e) => hir.names.get(&e.name).map(String::as_str),
            HirItem::Struct(s) => hir.names.get(&s.name).map(String::as_str),
            HirItem::Enum(e) => hir.names.get(&e.name).map(String::as_str),
            _ => None,
        })
        .collect();

    // A name the program declares here; else a type the root file imports,
    // known by its internal name.
    let declared = hir.names.values().any(|name| name == word);
    let word_name = match hir.root_types.get(word) {
        Some(internal) if !declared => internal.as_str(),
        _ => word,
    };
    let mut candidates = hir
        .names
        .iter()
        .filter(|(_, name)| name.as_str() == word_name);
    let symbol_id = candidates
        .clone()
        .find(|(_, name)| module_level.contains(name.as_str()))
        .or_else(|| candidates.next())
        .map(|(id, _)| *id)?;

    let typed = typed?;
    let ty = typed
        .types
        .get(&symbol_id)
        .or_else(|| typed.local_types.get(&symbol_id))?;
    Some(format!("{word}: {}", describe_type(ty)))
}

/// A diagnostic's fix, as a range in the file it edits (the fix is in the
/// same file as its diagnostic).
fn ranged_fix(
    fix: flux_diagnostics::Fix,
    source_indexes: &HashMap<SourceId, (LineIndex<'_>, &str)>,
    root_index: &LineIndex<'_>,
) -> RangedFix {
    let index = match source_indexes.get(&fix.span.source) {
        Some((index, _)) if fix.span.source != SourceId(0) => index,
        _ => root_index,
    };
    let (sl, sc, el, ec) = index.range(fix.span.start, fix.span.end);
    RangedFix {
        title: fix.title,
        start_line: sl as usize + 1,
        start_column: sc as usize + 1,
        end_line: el as usize + 1,
        end_column: ec as usize + 1,
        replacement: fix.replacement,
    }
}

/// The analyzed document is always [`SourceId`] 0 (the resolver's root, or the
/// lone buffer); other ids are imported modules whose own text maps the range.
fn to_ranged(
    bag: &flux_diagnostics::DiagnosticBag,
    contents: &str,
    sources: &[SourceFile],
) -> Vec<RangedDiagnostic> {
    let root_index = LineIndex::new(contents);
    let source_indexes: HashMap<SourceId, (LineIndex<'_>, &str)> = sources
        .iter()
        .map(|s| (s.id, (LineIndex::new(&s.contents), s.path.as_str())))
        .collect();
    let ranged = |span: Span, message: String, code: String, level: DiagnosticLevel| {
        let (index, path) = match source_indexes.get(&span.source) {
            Some((index, path)) if span.source != SourceId(0) => (index, Some(path.to_string())),
            _ => (&root_index, None),
        };
        let (sl, sc, el, ec) = index.range(span.start, span.end);
        RangedDiagnostic {
            start_line: sl as usize + 1,
            start_column: sc as usize + 1,
            end_line: el as usize + 1,
            end_column: ec as usize + 1,
            message,
            code,
            level,
            path,
            fix: None,
        }
    };
    let mut out = Vec::with_capacity(bag.errors.len() + bag.warnings.len());
    for e in &bag.errors {
        let mut diagnostic = ranged(
            e.label_span(),
            e.to_string(),
            e.code().to_string(),
            DiagnosticLevel::Error,
        );
        diagnostic.fix = e
            .fix()
            .map(|fix| ranged_fix(fix, &source_indexes, &root_index));
        out.push(diagnostic);
    }
    for w in &bag.warnings {
        let mut diagnostic = ranged(
            w.label_span(),
            w.to_string(),
            w.code().to_string(),
            DiagnosticLevel::Warning,
        );
        // The fix is in the same file as the warning.
        diagnostic.fix = w
            .fix()
            .map(|fix| ranged_fix(fix, &source_indexes, &root_index));
        out.push(diagnostic);
    }
    out
}

/// Prefix of the identifier being completed at `line`/`character` (may be empty).
pub fn completion_prefix(contents: &str, line: u32, character: u32) -> String {
    let offset = position_to_offset(contents, line, character);
    let before = &contents[..offset.min(contents.len())];
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !is_ident(*c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    before[start..].to_string()
}

/// Module-level outline entry for document symbols.
pub struct OutlineSymbol {
    pub name: String,
    pub span: Span,
    pub kind: OutlineKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineKind {
    Variable,
    Function,
    Event,
    Struct,
    Enum,
    Trait,
}

pub fn outline_symbols(hir: &HirProgram) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    for item in &hir.items {
        let entry = match item {
            HirItem::Binding(b) => hir.names.get(&b.name).map(|name| OutlineSymbol {
                name: name.clone(),
                span: b.span,
                kind: OutlineKind::Variable,
            }),
            HirItem::Fn(f) => hir.names.get(&f.name).map(|name| OutlineSymbol {
                name: name.clone(),
                span: f.span,
                kind: OutlineKind::Function,
            }),
            HirItem::Event(e) => hir.names.get(&e.name).map(|name| OutlineSymbol {
                name: name.clone(),
                span: e.span,
                kind: OutlineKind::Event,
            }),
            HirItem::Struct(s) => hir.names.get(&s.name).map(|name| OutlineSymbol {
                name: name.clone(),
                span: s.span,
                kind: OutlineKind::Struct,
            }),
            HirItem::Enum(e) => hir.names.get(&e.name).map(|name| OutlineSymbol {
                name: name.clone(),
                span: e.span,
                kind: OutlineKind::Enum,
            }),
            HirItem::Trait(t) => hir.names.get(&t.name).map(|name| OutlineSymbol {
                name: name.clone(),
                span: t.span,
                kind: OutlineKind::Trait,
            }),
            _ => None,
        };
        if let Some(sym) = entry {
            if !sym.name.starts_with("__") {
                out.push(sym);
            }
        }
    }
    out
}

/// The type of the local or parameter `name` declared last inside `range` of the
/// buffer, when the file type-checks.
pub fn local_type(
    analysis: &DocAnalysis,
    name: &str,
    range: &std::ops::Range<usize>,
) -> Option<String> {
    let hir = analysis.hir.as_ref()?;
    let typed = analysis.typed.as_ref()?;
    let source = buffer_source_id(analysis)?;
    hir.symbols
        .values()
        .filter(|s| {
            s.name == name
                && matches!(s.kind, SymbolKind::Local { .. } | SymbolKind::Param)
                && s.span.source == source
                && range.contains(&s.span.start)
        })
        .max_by_key(|s| s.span.start)
        .and_then(|s| {
            typed
                .local_types
                .get(&s.id)
                .or_else(|| typed.types.get(&s.id))
        })
        .map(|ty| describe_type(&unwrap_type(ty)))
}

/// `(byte offset just after the name, type)` for each binding in the buffer whose
/// type is not written in the source, for inlay hints.
pub fn inferred_bindings(analysis: &DocAnalysis, contents: &str) -> Vec<(usize, String)> {
    let (Some(hir), Some(typed), Some(source)) = (
        analysis.hir.as_ref(),
        analysis.typed.as_ref(),
        buffer_source_id(analysis),
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for symbol in hir.symbols.values() {
        if symbol.span.source != source
            || symbol.name.starts_with('_')
            || symbol.name == "self"
            || !matches!(
                symbol.kind,
                SymbolKind::Local { .. }
                    | SymbolKind::Param
                    | SymbolKind::Source
                    | SymbolKind::Derived
            )
        {
            continue;
        }
        // A symbol's span may cover its whole declaration.
        let Some(text) = contents.get(symbol.span.start..symbol.span.end) else {
            continue;
        };
        let Some(at) = find_word(text, &symbol.name) else {
            continue;
        };
        let end = symbol.span.start + at + symbol.name.len();
        if contents[end..].trim_start().starts_with(':') {
            continue;
        }
        let Some(ty) = typed
            .local_types
            .get(&symbol.id)
            .or_else(|| typed.types.get(&symbol.id))
        else {
            continue;
        };
        let ty = unwrap_type(ty);
        if !ty.is_error() {
            out.push((end, describe_type(&ty)));
        }
    }
    out.sort();
    out
}

/// Where `word` first occurs in `text` as a whole word.
fn find_word(text: &str, word: &str) -> Option<usize> {
    let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word)
        .map(|(at, _)| at)
        .find(|&at| !text[..at].ends_with(is_part) && !text[at + word.len()..].starts_with(is_part))
}

/// A user function's signature: its parameters and return type, as text.
pub fn user_signature(analysis: &DocAnalysis, name: &str) -> Option<(Vec<String>, Option<String>)> {
    let hir = analysis.hir.as_ref()?;
    let typed = analysis.typed.as_ref()?;
    let function = hir.items.iter().find_map(|item| match item {
        HirItem::Fn(f) if hir.names.get(&f.name).is_some_and(|n| n == name) => Some(f),
        _ => None,
    })?;
    let (types, ret) = match typed.types.get(&function.name).map(unwrap_type) {
        Some(Type::Func { params, ret }) => (params, Some(*ret)),
        _ => (Vec::new(), None),
    };
    let params = function
        .params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let param = hir.names.get(&p.name).cloned().unwrap_or_default();
            match types.get(i) {
                Some(ty) => format!("{param}: {}", describe_type(ty)),
                None => param,
            }
        })
        .collect();
    let ret = ret.filter(|r| *r != Type::Unit).map(|r| describe_type(&r));
    Some((params, ret))
}

/// Resolve the symbol under the cursor using the reference index.
pub fn symbol_at_position(
    analysis: &DocAnalysis,
    contents: &str,
    line: u32,
    character: u32,
) -> Option<SymbolId> {
    let hir = analysis.hir.as_ref()?;
    let index = analysis.references.as_ref()?;
    let offset = position_to_offset(contents, line, character);
    let source_id = buffer_source_id(analysis)?;
    symbol_at_offset(hir, index, source_id, offset)
}

/// Build rename edit ranges per file path for `symbol_id`.
pub fn rename_edits_for_symbol(
    analysis: &DocAnalysis,
    buffer_contents: &str,
    buffer_path: &str,
    symbol_id: SymbolId,
) -> HashMap<String, Vec<(u32, u32, u32, u32)>> {
    let Some(hir) = analysis.hir.as_ref() else {
        return HashMap::new();
    };
    let Some(index) = analysis.references.as_ref() else {
        return HashMap::new();
    };

    let sources = analysis_sources(analysis, buffer_contents, buffer_path);
    let spans = rename_spans(hir, index, symbol_id, &sources);
    let mut by_path: HashMap<String, Vec<(u32, u32, u32, u32)>> = HashMap::new();

    for span in spans {
        let path = analysis
            .source_paths
            .get(&span.source)
            .cloned()
            .unwrap_or_else(|| buffer_path.to_string());
        let text = sources
            .get(&span.source)
            .map(String::as_str)
            .unwrap_or(buffer_contents);
        by_path
            .entry(normalize_path(&path, buffer_path))
            .or_default()
            .push(byte_range_to_lsp(text, span.start, span.end));
    }

    by_path
}

fn buffer_source_id(analysis: &DocAnalysis) -> Option<SourceId> {
    // The analyzed document is the root, which comes first.
    if let Some(root) = analysis.sources.first() {
        return Some(root.id);
    }
    if analysis.source_paths.is_empty() {
        return Some(SourceId(0));
    }
    if analysis.source_paths.len() == 1 {
        return analysis.source_paths.keys().next().copied();
    }
    analysis
        .source_paths
        .iter()
        .find(|(_, p)| p.as_str() == "<buffer>")
        .map(|(id, _)| *id)
        .or_else(|| analysis.source_paths.keys().next().copied())
}

fn analysis_sources(
    analysis: &DocAnalysis,
    buffer_contents: &str,
    buffer_path: &str,
) -> HashMap<SourceId, String> {
    let mut map = HashMap::new();
    if analysis.source_paths.is_empty() {
        map.insert(SourceId(0), buffer_contents.to_string());
        return map;
    }
    for (id, path) in &analysis.source_paths {
        let text = if path == "<buffer>" || paths_equal(path, buffer_path) {
            buffer_contents.to_string()
        } else {
            analysis
                .sources
                .iter()
                .find(|source| source.id == *id)
                .map(|source| source.contents.clone())
                .unwrap_or_default()
        };
        map.insert(*id, text);
    }
    map
}

fn paths_equal(a: &str, b: &str) -> bool {
    std::path::Path::new(a) == std::path::Path::new(b)
}

fn normalize_path(path: &str, buffer_path: &str) -> String {
    if path == buffer_path || path == "<buffer>" {
        return buffer_path.to_string();
    }
    // The same file reached through a symlink is still the open buffer.
    let same = std::fs::canonicalize(path)
        .ok()
        .zip(std::fs::canonicalize(buffer_path).ok())
        .is_some_and(|(a, b)| a == b);
    if same {
        return buffer_path.to_string();
    }
    path.to_string()
}

/// Legacy text-based rename helper (superseded by [`rename_edits_for_symbol`]).
#[allow(dead_code)]
pub fn rename_occurrences(contents: &str, old_name: &str) -> Vec<(u32, u32, u32, u32)> {
    let mut edits = Vec::new();
    for (line_idx, line) in contents.lines().enumerate() {
        let mut col = 0usize;
        let chars: Vec<char> = line.chars().collect();
        while col < chars.len() {
            let start = col;
            while col < chars.len() && is_ident(chars[col]) {
                col += 1;
            }
            if col > start {
                let word: String = chars[start..col].iter().collect();
                if word == old_name {
                    let byte_start: usize = chars[..start].iter().map(|c| c.len_utf8()).sum();
                    let byte_end: usize = chars[..col].iter().map(|c| c.len_utf8()).sum();
                    edits.push((
                        line_idx as u32,
                        byte_start as u32,
                        line_idx as u32,
                        byte_end as u32,
                    ));
                }
            } else {
                col += 1;
            }
        }
    }
    edits
}

/// Hover range for a symbol name in `contents`; none for one declared in
/// another file.
pub fn hover_range_for_symbol(
    analysis: &DocAnalysis,
    contents: &str,
    word: &str,
) -> Option<(u32, u32, u32, u32)> {
    let loc = analysis.symbols.by_name.get(word)?;
    if buffer_source_id(analysis).is_some_and(|here| here != loc.span.source) {
        return None;
    }
    span_to_lsp_range(contents, &loc.span, analysis)
}

/// Extracts the identifier word touching or containing `offset` in `contents`.
pub fn word_at_offset(contents: &str, offset: usize) -> Option<&str> {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let bytes = contents.as_bytes();
    if offset > bytes.len() {
        return None;
    }
    let mut start = offset;
    while start > 0 && contents[..start].chars().next_back().is_some_and(is_ident) {
        start -= contents[..start].chars().next_back().unwrap().len_utf8();
    }
    let mut end = offset;
    while end < contents.len() && contents[end..].chars().next().is_some_and(is_ident) {
        end += contents[end..].chars().next().unwrap().len_utf8();
    }
    if start == end {
        None
    } else {
        Some(&contents[start..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_edits_respect_shadowing() {
        let src = "fn f() -> Int {\n  let x = 2\n  let y = x\n  return y\n}\n";
        let analysis = analyze_document(None, src);
        assert!(analysis.typed.is_some(), "{:?}", analysis.diagnostics);
        let sym = symbol_at_position(&analysis, src, 2, 10).expect("inner x");
        let edits = rename_edits_for_symbol(&analysis, src, "<buffer>", sym);
        let buffer_edits = edits.get("<buffer>").expect("buffer edits");
        assert_eq!(buffer_edits.len(), 2, "inner let + use");
    }

    #[test]
    fn symbol_index_finds_binding() {
        let src = "let threshold = 3\n";
        let analysis = analyze_document(None, src);
        let loc = analysis
            .symbols
            .by_name
            .get("threshold")
            .expect("threshold");
        assert_eq!(loc.path, "<buffer>");
    }

    #[test]
    fn member_completions_for_struct_field() {
        let src =
            "struct Point { x: Int, y: Int }\nlet p = Point { x: 1, y: 2 }\nlet scale = p.x\n";
        let analysis = analyze_document(None, src);
        assert!(analysis.typed.is_some(), "{:?}", analysis.diagnostics);
        let offset = position_to_offset(src, 2, 13);
        assert!(dot_member_access(src, offset));
        let items = member_completions(&analysis, src, 2, 13, |text| analyze_document(None, text));
        let labels: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"x"), "{labels:?}");
        assert!(labels.contains(&"y"), "{labels:?}");
    }

    #[test]
    fn member_completions_for_library_methods() {
        let src = "fn main() {\n    let xs = [3, 1]\n    let n = xs.len()\n}\n";
        let analysis = analyze_document(None, src);
        assert!(analysis.typed.is_some(), "{:?}", analysis.diagnostics);
        let items = member_completions(&analysis, src, 2, 15, |text| analyze_document(None, text));
        let labels: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"sorted"), "{labels:?}");
        assert!(labels.contains(&"push"), "{labels:?}");
        assert!(!labels.contains(&"split"), "{labels:?}");
    }

    #[test]
    fn member_completions_for_trait_method() {
        let src = "trait Display { fn to_string(x: Int) -> String; }\nimpl Display for Int { fn to_string(self: Int) -> String { \"i\" } }\nlet msg = (42).to_string()\n";
        let analysis = analyze_document(None, src);
        assert!(analysis.typed.is_some(), "{:?}", analysis.diagnostics);
        let items = member_completions(&analysis, src, 2, 14, |text| analyze_document(None, text));
        let labels: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"to_string"), "{labels:?}");
    }
}
