//! Module resolution for multi-file Flux programs.

pub mod lockfile;
mod manifest;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use flux_diagnostics::{span_to_miette, DiagnosticBag, FluxError, SourceFile, SourceId};
use flux_std::{export_in_std_module, flux_module, is_std_module, std_module_name};
use flux_syntax::{
    has_module_extension, parse_program, with_module_extension, ImportDecl, Item, Program,
};

pub use manifest::{
    load_path_dependencies, parse_manifest, DependencySpec, PackageManifest, PackageSection,
    PathDependency, PathsSection,
};

/// A resolved multi-module program ready for HIR lowering.
#[derive(Debug, Clone)]
pub struct ResolvedProgram {
    pub root: SourceFile,
    pub modules: Vec<LoadedModule>,
}

#[derive(Debug, Clone)]
pub struct LoadedModule {
    pub path: PathBuf,
    pub source: SourceFile,
    pub ast: Program,
    pub imports: Vec<ImportDecl>,
    /// Canonical file each entry of `imports` resolved to (`None` for a
    /// stdlib import), using this module's own package dependencies.
    pub import_targets: Vec<Option<PathBuf>>,
}

/// Import binding after validation — ready for HIR lowering.
#[derive(Debug, Clone)]
pub struct BoundImport {
    pub alias: String,
    pub module_index: usize,
    pub symbols: Vec<String>,
    pub span: flux_diagnostics::Span,
}

/// Resolved program with validated import graph (replaces flat `merge_modules`).
#[derive(Debug)]
pub struct LinkedProgram {
    pub root: SourceFile,
    pub modules: Vec<LoadedModule>,
    /// The root module's imports (same as `module_imports[0]`).
    pub imports: Vec<BoundImport>,
    /// Validated user-module imports of every module, by module index.
    pub module_imports: Vec<Vec<BoundImport>>,
}

/// Load and resolve a `.fl` file and its transitive imports.
pub fn resolve_file(path: &Path, diagnostics: &mut DiagnosticBag) -> Option<ResolvedProgram> {
    resolve_file_with_root(path, None, diagnostics)
}

/// Load and resolve a `.fl` file and its transitive imports, using `root_contents`
/// in place of the on-disk contents of `path` if provided. Imported modules are still
/// read from disk. This lets editor tooling (e.g. the LSP server) resolve imports for
/// an unsaved buffer without losing the in-memory edits to the root file.
pub fn resolve_file_with_root(
    path: &Path,
    root_contents: Option<&str>,
    diagnostics: &mut DiagnosticBag,
) -> Option<ResolvedProgram> {
    try_resolve_file_with_root(path, root_contents, diagnostics).ok()
}

/// Sources that were read before resolution failed, so callers can render
/// diagnostics against the file they point into (including imported modules).
#[derive(Debug, Clone, Default)]
pub struct ResolveFailure {
    pub sources: Vec<SourceFile>,
}

impl ResolveFailure {
    /// The source a diagnostic with `id` belongs to, if it was read.
    pub fn source(&self, id: SourceId) -> Option<&SourceFile> {
        self.sources.iter().find(|s| s.id == id)
    }
}

/// Like [`resolve_file_with_root`], but on failure returns every source read so far.
/// Failure always leaves at least one error in `diagnostics`.
pub fn try_resolve_file_with_root(
    path: &Path,
    root_contents: Option<&str>,
    diagnostics: &mut DiagnosticBag,
) -> Result<ResolvedProgram, ResolveFailure> {
    try_resolve_with_overlay(path, root_contents, HashMap::new(), diagnostics)
}

/// Like [`try_resolve_file_with_root`], reading imported files from `overlay`
/// (canonical path to contents) when it has them: an editor's unsaved buffers.
pub fn try_resolve_with_overlay(
    path: &Path,
    root_contents: Option<&str>,
    overlay: HashMap<PathBuf, String>,
    diagnostics: &mut DiagnosticBag,
) -> Result<ResolvedProgram, ResolveFailure> {
    let mut loader = ModuleLoader::new(path);
    loader.overlay = overlay;
    if let Some(manifest) = manifest::check_manifest(&loader.project_root, diagnostics) {
        // A manifest problem would otherwise drop dependencies silently.
        return Err(ResolveFailure {
            sources: vec![manifest],
        });
    }
    let loaded = loader.load_recursive(path, root_contents, None, diagnostics);
    match (loaded, loader.modules.first()) {
        (Some(()), Some(root)) => Ok(ResolvedProgram {
            root: root.source.clone(),
            modules: loader.modules,
        }),
        _ => {
            if !diagnostics.has_errors() {
                diagnostics.push(FluxError::Parse {
                    message: format!("failed to resolve {}", path.display()),
                    span: span_to_miette(flux_diagnostics::Span::DUMMY),
                    source_id: SourceId(0),
                });
            }
            let mut sources: Vec<SourceFile> =
                loader.modules.into_iter().map(|m| m.source).collect();
            sources.extend(loader.failed_source);
            Err(ResolveFailure { sources })
        }
    }
}

/// `path` with symlinks resolved; a file that exists only in an editor's
/// buffer still gets a stable form from its directory.
pub fn canonical_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

struct ModuleLoader {
    /// Contents to use instead of the file on disk, by canonical path.
    overlay: HashMap<PathBuf, String>,
    modules: Vec<LoadedModule>,
    seen: HashSet<PathBuf>,
    loading_stack: Vec<PathBuf>,
    project_root: PathBuf,
    path_deps: HashMap<String, PathBuf>,
    /// Path dependencies of every package seen so far, by package root.
    package_deps: HashMap<PathBuf, HashMap<String, PathBuf>>,
    next_id: u32,
    /// Source whose parse failed; it never becomes a [`LoadedModule`].
    failed_source: Option<SourceFile>,
}

impl ModuleLoader {
    fn new(root_path: &Path) -> Self {
        let project_root = find_project_root(root_path);
        let path_deps = load_path_dependencies(&project_root)
            .into_iter()
            .map(|d| (d.name, d.module_root))
            .collect();
        Self {
            overlay: HashMap::new(),
            modules: Vec::new(),
            seen: HashSet::new(),
            loading_stack: Vec::new(),
            project_root,
            path_deps,
            package_deps: HashMap::new(),
            next_id: 0,
            failed_source: None,
        }
    }

    /// Dependencies of the package containing `module_path`. A dependency
    /// package's own manifest is checked like the root's; on a problem the
    /// manifest becomes the failure source and `None` is returned.
    fn deps_for(
        &mut self,
        module_path: &Path,
        diagnostics: &mut DiagnosticBag,
    ) -> Option<(PathBuf, HashMap<String, PathBuf>)> {
        let package_root = find_project_root(module_path);
        let key = package_root.canonicalize().unwrap_or(package_root.clone());
        let root_key = self
            .project_root
            .canonicalize()
            .unwrap_or(self.project_root.clone());
        if key == root_key {
            return Some((self.project_root.clone(), self.path_deps.clone()));
        }
        if let Some(deps) = self.package_deps.get(&key) {
            return Some((package_root, deps.clone()));
        }
        if let Some(manifest) = manifest::check_manifest(&package_root, diagnostics) {
            self.failed_source = Some(manifest);
            return None;
        }
        let deps: HashMap<String, PathBuf> = load_path_dependencies(&package_root)
            .into_iter()
            .map(|d| (d.name, d.module_root))
            .collect();
        self.package_deps.insert(key, deps.clone());
        Some((package_root, deps))
    }

    fn alloc_id(&mut self) -> SourceId {
        let id = SourceId(self.next_id);
        self.next_id += 1;
        id
    }

    /// `import_site` is the `import` that requested `path` (none for the root);
    /// cycle and read errors point there because `path` may have no source.
    fn load_recursive(
        &mut self,
        path: &Path,
        override_contents: Option<&str>,
        import_site: Option<flux_diagnostics::Span>,
        diagnostics: &mut DiagnosticBag,
    ) -> Option<()> {
        let site = import_site.unwrap_or(flux_diagnostics::Span::DUMMY);
        let canonical = path.canonicalize().unwrap_or_else(|_| {
            let buffered = canonical_path(path);
            if self.overlay.contains_key(&buffered) {
                buffered
            } else {
                path.to_path_buf()
            }
        });
        if self.loading_stack.contains(&canonical) {
            let cycle = self
                .loading_stack
                .iter()
                .chain(std::iter::once(&canonical))
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(" -> ");
            diagnostics.push(FluxError::CyclicImport {
                cycle,
                span: span_to_miette(site),
                source_id: site.source,
            });
            return None;
        }
        if self.seen.contains(&canonical) {
            return Some(());
        }
        self.seen.insert(canonical.clone());
        self.loading_stack.push(canonical.clone());

        let contents = match override_contents {
            Some(c) => c.to_string(),
            None => match self
                .overlay
                .get(&canonical)
                .map_or_else(|| fs::read_to_string(&canonical), |c| Ok(c.clone()))
            {
                Ok(c) => c,
                Err(e) => {
                    diagnostics.push(FluxError::Parse {
                        message: format!("failed to read {}: {e}", canonical.display()),
                        span: span_to_miette(site),
                        source_id: site.source,
                    });
                    return None;
                }
            },
        };

        let source_id = self.alloc_id();
        let source = SourceFile {
            id: source_id,
            path: canonical.display().to_string(),
            contents: contents.clone(),
        };

        let mut local_diag = DiagnosticBag::new();
        let ast = parse_program(source_id, &contents, &mut local_diag);
        let failed = ast.is_none() || local_diag.has_errors();
        diagnostics.errors.extend(local_diag.errors);
        diagnostics.warnings.extend(local_diag.warnings);
        let Some(ast) = ast.filter(|_| !failed) else {
            self.failed_source = Some(source);
            return None;
        };

        let imports = extract_imports(&ast);
        let module_index = self.modules.len();
        let module = LoadedModule {
            path: canonical.clone(),
            source,
            ast,
            imports: imports.clone(),
            import_targets: Vec::new(),
        };
        self.modules.push(module);

        let base_dir = canonical.parent()?;
        let Some((package_root, package_deps)) = self.deps_for(&canonical, diagnostics) else {
            self.loading_stack.pop();
            return None;
        };
        let mut targets = Vec::with_capacity(imports.len());
        for import in imports {
            // A library module's name always means the library: a file of
            // that name beside the importer is not imported (it once was,
            // which made a file `collections.fl` with `import collections`
            // import itself).
            let written_in_flux = flux_module(&import.path);
            if written_in_flux.is_some() || std_module_name(&import.path).is_some() {
                let beside = base_dir.join(with_module_extension(
                    &import.path.replace('.', std::path::MAIN_SEPARATOR_STR),
                ));
                // Not the importing file itself (`collections.fl` may well
                // use the library's `collections`).
                if local_module_exists(base_dir, &import.path)
                    && canonical_path(&beside) != canonical
                {
                    diagnostics.push_warning(
                        flux_diagnostics::FluxWarning::ShadowedLibraryModule {
                            name: import.path.clone(),
                            file: with_module_extension(&import.path),
                            span: span_to_miette(import.span),
                            source_id: import.span.source,
                        },
                    );
                }
                let Some((file, contents)) = written_in_flux else {
                    targets.push(None);
                    continue;
                };
                self.load_recursive(
                    Path::new(file),
                    Some(contents),
                    Some(import.span),
                    diagnostics,
                )?;
                targets.push(Some(PathBuf::from(file)));
                continue;
            }
            let Some(import_path) = resolve_import_path(
                base_dir,
                &import.path,
                &package_root,
                &package_deps,
                &import,
                &self.overlay,
                diagnostics,
            ) else {
                self.loading_stack.pop();
                return None;
            };
            if !import_path.exists() && !self.overlay.contains_key(&canonical_path(&import_path)) {
                diagnostics.push(FluxError::Parse {
                    message: format!("module not found: {}", import.path),
                    span: span_to_miette(import.span),
                    source_id: import.span.source,
                });
                self.loading_stack.pop();
                return None;
            }
            self.load_recursive(&import_path, None, Some(import.span), diagnostics)?;
            targets.push(Some(import_path));
        }
        self.modules[module_index].import_targets = targets;
        self.loading_stack.pop();
        Some(())
    }
}

fn extract_imports(program: &Program) -> Vec<ImportDecl> {
    program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Import(imp) => Some(imp.clone()),
            _ => None,
        })
        .collect()
}

/// Walk upward from `start` to find the directory containing `flux.toml`.
pub fn find_project_root(start: &Path) -> PathBuf {
    // `main.fl` and `./main.fl` are the same file: an empty parent is the
    // current directory, or paths relative to the root would differ.
    let parent = || {
        start
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    };
    let mut dir = parent();
    loop {
        if dir.join("flux.toml").exists() {
            return dir;
        }
        if !dir.pop() {
            return parent();
        }
    }
}

fn resolve_import_path(
    base_dir: &Path,
    import_path: &str,
    project_root: &Path,
    path_deps: &HashMap<String, PathBuf>,
    import: &ImportDecl,
    overlay: &HashMap<PathBuf, String>,
    diagnostics: &mut DiagnosticBag,
) -> Option<PathBuf> {
    if import_path.contains("..")
        || import_path
            .split('.')
            .any(|segment| segment == ".." || segment.contains(".."))
    {
        diagnostics.push(FluxError::ImportEscape {
            path: import_path.to_string(),
            span: span_to_miette(import.span),
            source_id: import.span.source,
        });
        return None;
    }

    let segments: Vec<&str> = import_path.split('.').collect();
    let resolved = if let Some(dep_root) = segments.first().and_then(|s| path_deps.get(*s)) {
        let rest = segments[1..].join(std::path::MAIN_SEPARATOR_STR);
        if rest.is_empty() {
            dep_root.join(with_module_extension("lib"))
        } else if has_module_extension(&rest) {
            dep_root.join(&rest)
        } else {
            dep_root.join(with_module_extension(&rest))
        }
    } else {
        let path = import_path.replace('.', std::path::MAIN_SEPARATOR_STR);
        let with_ext = if has_module_extension(&path) {
            path
        } else {
            with_module_extension(&path)
        };
        let candidate = if is_std_module(import_path) && segments.len() == 1 {
            let local = base_dir.join(&with_ext);
            if local.exists() {
                local
            } else {
                project_root.join("stdlib").join(with_ext)
            }
        } else if segments.first() == Some(&"stdlib") {
            let rest: Vec<&str> = segments[1..].to_vec();
            let rest_path = if rest.is_empty() {
                "prelude".to_string()
            } else {
                rest.join(std::path::MAIN_SEPARATOR_STR)
            };
            let rest_ext = if has_module_extension(&rest_path) {
                rest_path
            } else {
                with_module_extension(&rest_path)
            };
            project_root.join("stdlib").join(rest_ext)
        } else {
            base_dir.join(with_ext)
        };
        candidate
    };

    let canonical = canonical_path(&resolved);
    if !canonical.exists() && !overlay.contains_key(&canonical) {
        diagnostics.push(FluxError::Parse {
            message: format!("module not found: {import_path}"),
            span: span_to_miette(import.span),
            source_id: import.span.source,
        });
        return None;
    }
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let within_project = canonical.starts_with(&root);
    let within_dep = path_deps.values().any(|dep| {
        dep.canonicalize()
            .map(|c| canonical.starts_with(&c))
            .unwrap_or_else(|_| canonical.starts_with(dep))
    });
    if !within_project && !within_dep {
        diagnostics.push(FluxError::ImportEscape {
            path: import_path.to_string(),
            span: span_to_miette(import.span),
            source_id: import.span.source,
        });
        return None;
    }
    Some(canonical)
}

/// Validate imports and build a linked program for qualified-name lowering.
pub fn link_modules(
    resolved: &ResolvedProgram,
    diagnostics: &mut DiagnosticBag,
) -> Option<LinkedProgram> {
    let path_index: HashMap<PathBuf, usize> = resolved
        .modules
        .iter()
        .enumerate()
        .map(|(i, m)| (m.path.clone(), i))
        .collect();
    let mut module_imports = Vec::with_capacity(resolved.modules.len());
    for module in &resolved.modules {
        module_imports.push(bind_module_imports(
            module,
            resolved,
            &path_index,
            diagnostics,
        )?);
    }
    Some(LinkedProgram {
        root: resolved.root.clone(),
        modules: resolved.modules.clone(),
        imports: module_imports.first().cloned().unwrap_or_default(),
        module_imports,
    })
}

/// Validates one module's user-module imports against the exports of the
/// modules they resolved to (recorded by the loader).
fn bind_module_imports(
    module: &LoadedModule,
    resolved: &ResolvedProgram,
    path_index: &HashMap<PathBuf, usize>,
    diagnostics: &mut DiagnosticBag,
) -> Option<Vec<BoundImport>> {
    let mut imports = Vec::new();
    for (import, target) in module.imports.iter().zip(&module.import_targets) {
        let Some(target) = target else { continue };
        let alias = import.alias.clone().unwrap_or_else(|| {
            import
                .path
                .split('.')
                .next_back()
                .unwrap_or(&import.path)
                .to_string()
        });
        let Some(&module_index) = path_index.get(target) else {
            diagnostics.push(FluxError::Parse {
                message: format!("module not found: {}", import.path),
                span: span_to_miette(import.span),
                source_id: import.span.source,
            });
            return None;
        };
        let target_module = &resolved.modules[module_index];
        if let Some(std_name) = std_module_name(&import.path) {
            for sym in &import.symbols {
                if !export_in_std_module(std_name, sym) {
                    diagnostics.push(FluxError::UnknownExport {
                        module: import.path.clone(),
                        name: sym.clone(),
                        span: span_to_miette(import.span),
                        source_id: import.span.source,
                        help: Some(flux_diagnostics::export_help(
                            std_name,
                            sym,
                            flux_std::std_module_exports(std_name)
                                .unwrap_or_default()
                                .iter()
                                .copied(),
                        )),
                    });
                    return None;
                }
            }
        } else if import.symbols.is_empty() {
            for export in pub_export_names(&target_module.ast) {
                if !export_exists(&target_module.ast, &export) {
                    diagnostics.push(FluxError::UnknownExport {
                        module: import.path.clone(),
                        name: export,
                        span: span_to_miette(import.span),
                        source_id: import.span.source,
                        help: None,
                    });
                    return None;
                }
            }
        } else {
            for sym in &import.symbols {
                if declares_private(&target_module.ast, sym) {
                    diagnostics.push(FluxError::PrivateImport {
                        module: import.path.clone(),
                        name: sym.clone(),
                        span: span_to_miette(import.span),
                        source_id: import.span.source,
                    });
                    return None;
                }
                if !is_pub_export(&target_module.ast, sym) {
                    let exports = pub_export_names(&target_module.ast);
                    diagnostics.push(FluxError::UnknownExport {
                        module: import.path.clone(),
                        name: sym.clone(),
                        span: span_to_miette(import.span),
                        source_id: import.span.source,
                        help: Some(flux_diagnostics::export_help(
                            &import.path,
                            sym,
                            exports.iter().map(String::as_str),
                        )),
                    });
                    return None;
                }
            }
        }
        imports.push(BoundImport {
            alias,
            module_index,
            symbols: import.symbols.clone(),
            span: import.span,
        });
    }
    Some(imports)
}

fn local_module_exists(base_dir: &Path, import_path: &str) -> bool {
    let path = import_path.replace('.', std::path::MAIN_SEPARATOR_STR);
    base_dir.join(with_module_extension(&path)).exists()
}

fn pub_export_names(program: &Program) -> Vec<String> {
    program
        .items
        .iter()
        .filter_map(export_name_if_pub)
        .collect()
}

fn export_name_if_pub(item: &Item) -> Option<String> {
    match item {
        Item::Fn(f) if f.pub_ => Some(f.name.name.clone()),
        Item::Live(l) if l.pub_ => Some(l.name.name.clone()),
        Item::Extern(e) if e.pub_ => Some(e.name.name.clone()),
        Item::RFn(f) if f.pub_ => Some(f.name.name.clone()),
        Item::Struct(s) if s.pub_ => Some(s.name.name.clone()),
        Item::Enum(e) if e.pub_ => Some(e.name.name.clone()),
        Item::Trait(t) if t.pub_ => Some(t.name.name.clone()),
        Item::Event(e) if e.pub_ => Some(e.name.name.clone()),
        Item::Let(l) if l.pub_ => l.pattern.primary_name().map(|n| n.to_string()),
        Item::Derived(d) if d.pub_ => d.pattern.primary_name().map(|n| n.to_string()),
        Item::Const(c) if c.pub_ => Some(c.name.name.clone()),
        _ => None,
    }
}

fn export_exists(program: &Program, name: &str) -> bool {
    program
        .items
        .iter()
        .any(|item| export_name_if_pub(item).as_deref() == Some(name))
}

/// Whether `program` declares `name` without `pub`.
fn declares_private(program: &Program, name: &str) -> bool {
    program.items.iter().any(|item| {
        let (pub_, declared) = match item {
            Item::Fn(f) => (f.pub_, Some(f.name.name.as_str())),
            Item::Live(l) => (l.pub_, Some(l.name.name.as_str())),
            Item::Extern(e) => (e.pub_, Some(e.name.name.as_str())),
            Item::RFn(f) => (f.pub_, Some(f.name.name.as_str())),
            Item::Struct(s) => (s.pub_, Some(s.name.name.as_str())),
            Item::Enum(e) => (e.pub_, Some(e.name.name.as_str())),
            Item::Trait(t) => (t.pub_, Some(t.name.name.as_str())),
            Item::Event(e) => (e.pub_, Some(e.name.name.as_str())),
            Item::Let(l) => (l.pub_, l.pattern.primary_name()),
            Item::Derived(d) => (d.pub_, d.pattern.primary_name()),
            Item::Const(c) => (c.pub_, Some(c.name.name.as_str())),
            _ => (true, None),
        };
        !pub_ && declared == Some(name)
    })
}

fn is_pub_export(program: &Program, name: &str) -> bool {
    export_exists(program, name)
}

/// Root module AST with import declarations removed.
pub fn root_program(linked: &LinkedProgram) -> Program {
    let root_mod = linked.modules.first().expect("root module");
    let items: Vec<Item> = root_mod
        .ast
        .items
        .iter()
        .filter(|item| !matches!(item, Item::Import(_)))
        .cloned()
        .collect();
    Program {
        source: root_mod.ast.source,
        items,
    }
}

/// Merge all module ASTs into a single program (imports elided, symbols prefixed).
/// Deprecated: use [`link_modules`] + [`lower_linked_program`] instead.
pub fn merge_modules(resolved: &ResolvedProgram) -> Program {
    let root_mod = resolved.modules.first().expect("at least root module");
    let mut items: Vec<Item> = root_mod
        .ast
        .items
        .iter()
        .filter(|item| !matches!(item, Item::Import(_)))
        .cloned()
        .collect();

    let mut imported_items = Vec::new();
    for import in &root_mod.imports {
        let prefix = import.path.split('.').next_back().unwrap_or(&import.path);
        for mod_ in resolved.modules.iter().skip(1) {
            let matches = mod_.path.file_stem().map(|s| s == prefix).unwrap_or(false);
            if matches {
                reexport_symbols(&mut imported_items, &mod_.ast, prefix, &import.symbols);
            }
        }
    }

    imported_items.append(&mut items);

    Program {
        source: root_mod.ast.source,
        items: imported_items,
    }
}

fn reexport_symbols(items: &mut Vec<Item>, module: &Program, prefix: &str, symbols: &[String]) {
    let prefix_name = prefix.split('.').next_back().unwrap_or(prefix);
    for item in &module.items {
        match item {
            Item::Fn(f) if symbols.is_empty() || symbols.contains(&f.name.name) => {
                let mut renamed = f.clone();
                renamed.name.name = format!("{prefix_name}_{}", f.name.name);
                items.push(Item::Fn(renamed));
            }
            Item::Let(l)
                if symbols.is_empty()
                    || l.pattern
                        .primary_name()
                        .is_some_and(|n| symbols.contains(&n.to_string())) =>
            {
                let mut renamed = l.clone();
                if let Some(name) = renamed.pattern.primary_name() {
                    renamed.pattern = flux_syntax::LetPattern::Ident(flux_syntax::Ident {
                        name: format!("{}_{}", prefix_name, name),
                        span: renamed.pattern.span(),
                    });
                }
                items.push(Item::Let(renamed));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_import_math_integration() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../programs/ok/modules/import_math.fl");
        let mut diag = DiagnosticBag::new();
        let resolved = resolve_file(&path, &mut diag).expect("resolve");
        assert_eq!(resolved.modules.len(), 2, "diag: {:?}", diag.errors);
        let linked = link_modules(&resolved, &mut diag).expect("link");
        assert_eq!(linked.imports.len(), 1);
        assert_eq!(linked.imports[0].alias, "m");
    }

    #[test]
    fn resolves_path_dependency_import() {
        let root = std::env::temp_dir().join(format!("flux_path_dep_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("libs/utils")).unwrap();
        std::fs::write(
            root.join("flux.toml"),
            r#"
[package]
name = "app"
version = "0.1.0"
entry = "main.fl"

[dependencies]
utils = { path = "libs/utils" }
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("libs/utils/flux.toml"),
            r#"
[package]
name = "utils"
version = "0.1.0"
entry = "lib.fl"

[paths]
src = "."
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("libs/utils/helpers.fl"),
            "pub fn twice(x: Int) -> Int { x * 2 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("main.fl"),
            "import utils.helpers as h\n\nlet result = h.twice(3)\n",
        )
        .unwrap();

        let mut diag = DiagnosticBag::new();
        let resolved = resolve_file(&root.join("main.fl"), &mut diag).expect("resolve path dep");
        assert_eq!(resolved.modules.len(), 2, "diag: {:?}", diag.errors);
        let linked = link_modules(&resolved, &mut diag).expect("link");
        assert_eq!(linked.imports.len(), 1);
        assert_eq!(linked.imports[0].alias, "h");

        let _ = std::fs::remove_dir_all(&root);
    }
}
