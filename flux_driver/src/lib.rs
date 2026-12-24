//! Shared compiler driver — single entry point for CLI, LSP and tests.

mod cache;
mod options;
mod paths;
mod pipeline;

pub use cache::{
    cache_key_for_path, cache_matches, deserialize_program, get_analysis_cache, serialize_program,
    CompileCache, WEB_RUNTIME_MARK,
};
pub use flux_resolve::canonical_path;
pub use options::{CompileOptions, CompilePhase};
pub use paths::{
    build_dir, cache_dir, ensure_project_dirs, project_dir, BUILD_DIR, CACHE_DIR, PROJECT_DIR,
};
pub use pipeline::{
    analyze_document, analyze_document_with, build_file, check_file, compile, compile_file,
    compile_file_with_host, compile_with_mode, compile_with_options, exit_status, source_from,
    Analyzed, Built, Checked, CompileFailed, Compiled,
};
