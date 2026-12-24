use std::fs;
use std::process;

use clap::{Parser, Subcommand};
use flux_cli::manifest::{init_project, PackageManifest};
use flux_cli::output::{print_jit_stats, print_runtime_with, report_failure, report_warnings};
use flux_cli::pipeline::{check_file as typecheck_file, compile_file_with_options, CompileOptions};
use flux_cli::{repl, serve, web};
use flux_fmt::format_source;
use flux_lsp::analyze_source;
use flux_runtime::ExecutionMode;

mod blocks;

#[global_allocator]
static ALLOCATOR: blocks::Blocks = blocks::Blocks;

#[derive(Parser)]
#[command(name = "flux", about = "Flux reactive language compiler and runner")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Parse, type-check, and execute a .fl file (defaults to the `flux.toml` entry point)
    Run {
        /// Path to the source file (defaults to the entry point declared in ./flux.toml)
        file: Option<String>,
        /// Enable the experimental Cranelift JIT backend
        #[arg(long, conflicts_with = "vm")]
        jit: bool,
        /// Run on the VM interpreter instead of the JIT
        #[arg(long)]
        vm: bool,
        /// Skip the project `.flux/cache` compile cache
        #[arg(long)]
        no_cache: bool,
        /// Suppress the "--- Flux runtime ---" banner
        #[arg(long)]
        quiet: bool,
        /// Also print declared events and watch/on effect handlers
        #[arg(long)]
        verbose: bool,
        /// Fail instead of updating flux.lock when dependencies changed
        #[arg(long)]
        locked: bool,
        /// Arguments for the program, after `--` (read with `args()` from `io`)
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run every `fn test_*()` in the project's .fl files (filter: substring of `file::name`)
    Test {
        /// Only run tests whose `file::name` contains this text
        filter: Option<String>,
        /// Run tests with the experimental Cranelift JIT backend
        #[arg(long, conflicts_with = "vm")]
        jit: bool,
        /// Run tests on the VM interpreter
        #[arg(long)]
        vm: bool,
        /// Fail instead of updating flux.lock when dependencies changed
        #[arg(long)]
        locked: bool,
    },
    /// Parse and type-check without running (defaults to the `flux.toml` entry point)
    Check {
        /// Path to the source file (defaults to the entry point declared in ./flux.toml)
        file: Option<String>,
        /// Fail instead of updating flux.lock when dependencies changed
        #[arg(long)]
        locked: bool,
        /// Where the program will run: `cli` (default) or `web` (checked
        /// only: no files, processes, environment, or standard input)
        #[arg(long, default_value = "cli")]
        target: String,
    },
    /// Build a program for a web page: a folder for any server of files
    Build {
        /// Path to the source file (defaults to the entry point declared in ./flux.toml)
        file: Option<String>,
        /// What to build for: `web`
        #[arg(long)]
        target: String,
        /// The folder to write (default: `dist`, beside flux.toml when no file is given)
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Fail instead of updating flux.lock when dependencies changed
        #[arg(long)]
        locked: bool,
    },
    /// Show a program's web page on this computer, built again at each load
    Serve {
        /// Path to the source file (defaults to the entry point declared in ./flux.toml)
        file: Option<String>,
        /// The port on 127.0.0.1
        #[arg(long, default_value_t = 8000)]
        port: u16,
        /// Fail instead of updating flux.lock when dependencies changed
        #[arg(long)]
        locked: bool,
    },
    /// Interactive read-eval-print loop
    Repl {
        /// Enable the experimental Cranelift JIT backend
        #[arg(long, conflicts_with = "vm")]
        jit: bool,
        /// Run on the VM interpreter instead of the JIT
        #[arg(long)]
        vm: bool,
    },
    /// Format a .fl file (prints to stdout by default)
    Fmt {
        /// Path to the source file
        file: String,
        /// Write the formatted output back to the file instead of printing it
        #[arg(long)]
        write: bool,
        /// Exit with status 1 if the file would change
        #[arg(long)]
        check: bool,
    },
    /// Create or update flux.lock for the project's path dependencies
    Lock {
        /// Only check that flux.lock is up to date (exit 1 if not); write nothing
        #[arg(long)]
        check: bool,
    },
    /// Initialize a new Flux project with flux.toml
    Init {
        /// Project directory (default: current directory)
        #[arg(default_value = ".")]
        path: String,
        /// Package name
        #[arg(long)]
        name: Option<String>,
        /// Create a library package (`lib.fl` + `lib_test.fl`) instead of an app
        #[arg(long)]
        lib: bool,
    },
    /// Emit LSP-style JSON diagnostics for a file (one-shot; deprecated, prefer `lsp-server`)
    Lsp {
        /// Path to the source file
        file: String,
    },
    /// Run the full stdio Language Server (diagnostics + hover + completion)
    LspServer,
    /// Explain an error or warning code in detail (`flux explain E002`)
    Explain {
        /// The code, such as `E002` or `2`
        code: String,
    },
    /// Experimental: rewrite older forms to the current syntax (the fixes of warnings E026 and E027, and the 0.0 binding syntax)
    Migrate {
        /// File or directory to migrate (prints diff to stdout by default)
        path: String,
        /// Write changes in place
        #[arg(long)]
        write: bool,
    },
}

fn main() {
    // Programs run on this thread.
    blocks::keep_lists_here();
    let cli = Cli::parse();
    let exit = match cli.command {
        Commands::Run {
            file,
            jit,
            vm,
            no_cache,
            quiet,
            verbose,
            locked,
            args,
        } => {
            flux_std::set_program_args(args);
            run_file(
                file.as_deref(),
                use_jit(jit, vm),
                no_cache,
                quiet,
                verbose,
                locked,
            )
            .unwrap_or(1)
        }
        Commands::Test {
            filter,
            jit,
            vm,
            locked,
        } => {
            let root = find_manifest()
                .and_then(|m| m.parent().map(std::path::Path::to_path_buf))
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            if sync_project_lock(&root, locked).is_err() {
                std::process::exit(1);
            }
            let mode = if use_jit(jit, vm) {
                ExecutionMode::Jit
            } else {
                ExecutionMode::Vm
            };
            flux_cli::test_runner::run_tests(&root, filter.as_deref(), mode)
        }
        Commands::Check {
            file,
            locked,
            target,
        } => {
            let Some(target) = flux_std::Target::parse(&target) else {
                eprintln!("error: unknown target `{target}`; the targets are `cli` and `web`");
                std::process::exit(1);
            };
            flux_std::set_target(target);
            match check_file(file.as_deref(), locked) {
                Ok(()) => 0,
                Err(()) => 1,
            }
        }
        Commands::Build {
            file,
            target,
            out,
            locked,
        } => match build_cmd(file.as_deref(), &target, out, locked) {
            Ok(()) => 0,
            Err(()) => 1,
        },
        Commands::Serve { file, port, locked } => match serve_cmd(file.as_deref(), port, locked) {
            Ok(()) => 0,
            Err(()) => 1,
        },
        Commands::Repl { jit, vm } => repl::run(use_jit(jit, vm)).map_or(1, |_| 0),
        Commands::Fmt { file, write, check } => match fmt_file(&file, write, check) {
            Ok(()) => 0,
            Err(()) => 1,
        },
        Commands::Lock { check } => match lock_cmd(check) {
            Ok(()) => 0,
            Err(()) => 1,
        },
        Commands::Init { path, name, lib } => match init_cmd(&path, name, lib) {
            Ok(()) => 0,
            Err(()) => 1,
        },
        Commands::Lsp { file } => match lsp_file(&file) {
            Ok(()) => 0,
            Err(()) => 1,
        },
        Commands::LspServer => match flux_lsp::server::run() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("flux lsp-server error: {e}");
                1
            }
        },
        Commands::Explain { code } => match flux_cli::explain::explain(&code) {
            Some(text) => {
                print!("{text}");
                0
            }
            None => {
                eprintln!(
                    "error: no explanation for `{code}`; codes run from E000 to {}",
                    flux_cli::explain::last_code()
                );
                1
            }
        },
        Commands::Migrate { path, write } => match migrate_cmd(&path, write) {
            Ok(()) => 0,
            Err(()) => 1,
        },
    };
    process::exit(exit);
}

/// Resolves the file to run: the explicit `file` argument if given, otherwise
/// the entry point declared in the nearest `flux.toml` in the current
/// directory or one of its parents.
fn resolve_run_target(file: Option<&str>) -> Result<String, ()> {
    if let Some(file) = file {
        return Ok(file.to_string());
    }
    let Some(manifest_path) = find_manifest() else {
        eprintln!("no file given and no flux.toml found in this directory or any parent");
        return Err(());
    };
    let manifest = PackageManifest::load(&manifest_path).map_err(|e| {
        eprintln!("{e:?}");
    })?;
    Ok(manifest
        .entry_path(&manifest_path)
        .to_string_lossy()
        .into_owned())
}

/// The nearest `flux.toml` in the current directory or one of its parents.
fn find_manifest() -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    cwd.ancestors()
        .map(|dir| dir.join("flux.toml"))
        .find(|path| path.is_file())
}

/// Engine choice: `--vm` > `--jit` > `FLUX_JIT=0|1` > `flux.toml` `[run] jit` > VM.
fn use_jit(cli_jit: bool, cli_vm: bool) -> bool {
    if cli_vm {
        return false;
    }
    if cli_jit {
        return true;
    }
    match std::env::var("FLUX_JIT").ok().as_deref() {
        Some("0") => return false,
        Some("1") => return true,
        _ => {}
    }
    find_manifest()
        .and_then(|path| PackageManifest::load(&path).ok())
        .is_some_and(|manifest| manifest.run.jit)
}

/// Runs a program and returns the process exit status. With a `fn main`, the
/// program owns stdout: `main` runs after module initialization, its `Int`
/// result is the exit status (Unit = 0), and no banner or binding dump is
/// printed. Without `main`, the reactive state is printed as before.
fn run_file(
    file: Option<&str>,
    jit: bool,
    no_cache: bool,
    quiet: bool,
    verbose: bool,
    locked: bool,
) -> Result<i32, ()> {
    let path = resolve_run_target(file)?;
    sync_project_lock(
        &flux_resolve::find_project_root(std::path::Path::new(&path)),
        locked,
    )?;
    let mode = if jit {
        ExecutionMode::Jit
    } else {
        ExecutionMode::Vm
    };
    let mut options = CompileOptions::run(mode);
    if no_cache {
        options = options.without_cache();
    }

    match compile_file_with_options(std::path::Path::new(&path), options) {
        Ok(mut compiled) => {
            let _ = report_warnings(&compiled.source, &compiled.sources, &compiled.warnings);
            if compiled.executor.function_arity("main") == Some(0) {
                // After `main`, the program's timers and events run.
                let status = match run_main(&mut compiled.executor) {
                    Ok(status) => run_events(&mut compiled.executor, status),
                    Err(status) => status,
                };
                if verbose {
                    if let Some(stats) = compiled.executor.jit_stats() {
                        print_jit_stats(&stats);
                    }
                }
                return Ok(status);
            }
            let status = run_events(&mut compiled.executor, 0);
            if status != 0 {
                return Ok(status);
            }
            if !quiet {
                println!("--- Flux runtime ---");
            }
            print_runtime_with(&compiled.executor, verbose);
            if verbose {
                if let Some(stats) = compiled.executor.jit_stats() {
                    print_jit_stats(&stats);
                }
            }
            Ok(0)
        }
        Err(failed) => {
            // `exit(code)` while the module initializes.
            if let Some(code) = flux_std::take_exit_code() {
                return Ok(code);
            }
            report_failure(failed.source(), &failed.sources, &failed.diagnostics).map(|()| 1)
        }
    }
}

/// Runs the program's timers and outside events until none is left or it
/// calls `stop()`; `status` is the exit status `main` gave.
fn run_events(executor: &mut flux_runtime::Executor, status: i32) -> i32 {
    match executor.run_event_loop() {
        Ok(()) => status,
        Err(err) => {
            let code = flux_std::take_exit_code();
            if let (flux_runtime::ArithError::Exit, Some(code)) = (err.kind, code) {
                return code;
            }
            eprintln!("error: {err:#}");
            1
        }
    }
}

/// Calls `main`: `Ok` with the exit status it gives, or `Err` with the
/// status after a failure (reported) or `exit(code)`.
fn run_main(executor: &mut flux_runtime::Executor) -> Result<i32, i32> {
    match executor.call("main", &[]) {
        Ok(value) => flux_driver::exit_status(&value).map_err(|message| {
            eprintln!("error: {message}");
            1
        }),
        Err(err) => {
            // `exit(code)` stops the program on purpose.
            let code = flux_std::take_exit_code();
            if let (flux_runtime::ArithError::Exit, Some(code)) = (err.kind, code) {
                return Err(code);
            }
            eprintln!("error: {err:#}");
            Err(1)
        }
    }
}

/// `flux lock [--check]` for the project around the current directory.
fn lock_cmd(check: bool) -> Result<(), ()> {
    let Some(root) = find_manifest().and_then(|m| m.parent().map(std::path::Path::to_path_buf))
    else {
        eprintln!("error: no flux.toml in this directory or its parents");
        return Err(());
    };
    let missing = flux_resolve::lockfile::missing_dependencies(&root);
    if !missing.is_empty() {
        for dir in missing {
            eprintln!("error: path dependency not found: {}", dir.display());
        }
        return Err(());
    }
    match flux_resolve::lockfile::sync_lock(&root, check) {
        Ok(flux_resolve::lockfile::LockStatus::NoDependencies) => {
            println!("no dependencies; no flux.lock needed");
            Ok(())
        }
        Ok(flux_resolve::lockfile::LockStatus::UpToDate) => {
            println!("flux.lock is up to date");
            Ok(())
        }
        Ok(flux_resolve::lockfile::LockStatus::Written) => {
            println!("wrote flux.lock");
            Ok(())
        }
        Err(message) => {
            eprintln!("error: {message}");
            Err(())
        }
    }
}

/// Creates or refreshes `flux.lock` for a project with dependencies; with
/// `locked`, a missing or stale lock is an error and nothing runs.
fn sync_project_lock(project_root: &std::path::Path, locked: bool) -> Result<(), ()> {
    if !project_root.join("flux.toml").exists() {
        return Ok(());
    }
    flux_resolve::lockfile::sync_lock(project_root, locked)
        .map(|_| ())
        .map_err(|message| eprintln!("error: {message}"))
}

fn check_file(file: Option<&str>, locked: bool) -> Result<(), ()> {
    let path = resolve_run_target(file)?;
    sync_project_lock(
        &flux_resolve::find_project_root(std::path::Path::new(&path)),
        locked,
    )?;
    match typecheck_file(std::path::Path::new(&path)) {
        Ok(compiled) => {
            let _ = report_warnings(&compiled.source, &compiled.sources, &compiled.warnings);
            println!("ok");
            Ok(())
        }
        Err(failed) => report_failure(failed.source(), &failed.sources, &failed.diagnostics),
    }
}

/// `flux build --target web`.
fn build_cmd(
    file: Option<&str>,
    target: &str,
    out: Option<std::path::PathBuf>,
    locked: bool,
) -> Result<(), ()> {
    if target != "web" {
        eprintln!(
            "error: `flux build` builds for `web` only; `flux run` runs a program on this computer"
        );
        return Err(());
    }
    let path = std::path::PathBuf::from(resolve_run_target(file)?);
    sync_project_lock(&flux_resolve::find_project_root(&path), locked)?;
    let out = out.unwrap_or_else(|| {
        let beside = match file {
            Some(_) => None,
            None => find_manifest(),
        };
        beside.map_or_else(|| "dist".into(), |manifest| manifest.with_file_name("dist"))
    });
    web::build(&path, &out).map_err(report_web_error)?;
    println!("built {}", out.display());
    Ok(())
}

/// `flux serve`.
fn serve_cmd(file: Option<&str>, port: u16, locked: bool) -> Result<(), ()> {
    let path = std::path::PathBuf::from(resolve_run_target(file)?);
    sync_project_lock(&flux_resolve::find_project_root(&path), locked)?;
    // Errors in the program show at once, and can be corrected while it runs.
    if let Err(err @ web::WebError::Other(_)) = web::page_files(&path) {
        report_web_error(err);
        return Err(());
    }
    let listener = serve::listen(port).map_err(|e| {
        eprintln!("error: cannot use port {port}: {e}; name another one with `--port`");
    })?;
    let port = listener.local_addr().map_or(port, |a| a.port());
    println!("http://127.0.0.1:{port}/ (Ctrl+C stops it)");
    serve::serve(&path, listener);
    Ok(())
}

fn report_web_error(err: web::WebError) {
    if let web::WebError::Other(message) = err {
        eprintln!("error: {message}");
    }
}

fn fmt_file(path: &str, write: bool, check: bool) -> Result<(), ()> {
    let contents = std::fs::read_to_string(path).map_err(|e| {
        eprintln!("failed to read {path}: {e}");
    })?;
    let formatted = format_source(&contents).map_err(|diagnostics| {
        for diag in &diagnostics.errors {
            eprintln!("{diag}");
        }
    })?;
    if check {
        if formatted != contents {
            eprintln!("{path}: would reformat");
            return Err(());
        }
        return Ok(());
    }
    if write {
        std::fs::write(path, &formatted).map_err(|e| {
            eprintln!("failed to write {path}: {e}");
        })?;
    } else {
        print!("{formatted}");
    }
    Ok(())
}

fn init_cmd(path: &str, name: Option<String>, lib: bool) -> Result<(), ()> {
    let dir = std::path::Path::new(path);
    let pkg_name = name.unwrap_or_else(|| {
        dir.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("my_app")
            .to_string()
    });
    init_project(dir, &pkg_name, lib).map_err(|e| {
        eprintln!("{e:?}");
    })?;
    let kind = if lib { "library" } else { "project" };
    println!("Created Flux {kind} `{pkg_name}` in {}", dir.display());
    Ok(())
}

fn lsp_file(path: &str) -> Result<(), ()> {
    let contents = std::fs::read_to_string(path).map_err(|e| {
        eprintln!("failed to read {path}: {e}");
    })?;
    let diags = analyze_source(path, &contents);
    println!(
        "{}",
        serde_json::to_string_pretty(&diags).unwrap_or_else(|_| "[]".into())
    );
    Ok(())
}

fn migrate_cmd(path: &str, write: bool) -> Result<(), ()> {
    use flux_cli::migrate::{apply_compiler_fixes, migrate_file, migrate_source, migrate_tree};

    let p = std::path::Path::new(path);
    if p.is_dir() {
        let results = migrate_tree(p, write).map_err(|e| {
            eprintln!("{e:?}");
        })?;
        for (file, changed) in results {
            if changed {
                if write {
                    println!("migrated {}", file.display());
                } else {
                    let input = fs::read_to_string(&file).map_err(|e| {
                        eprintln!("read {}: {e}", file.display());
                    })?;
                    let output = apply_compiler_fixes(&file, &migrate_source(&input));
                    println!("--- {}\n+++ migrated\n{output}", file.display());
                }
            }
        }
        return Ok(());
    }

    let (output, changed) = migrate_file(p, write).map_err(|e| {
        eprintln!("{e:?}");
    })?;
    if write {
        if changed {
            println!("migrated {}", p.display());
        } else {
            println!("no changes needed for {}", p.display());
        }
    } else if changed {
        print!("{output}");
    } else {
        let input = fs::read_to_string(p).map_err(|e| {
            eprintln!("read {}: {e}", p.display());
        })?;
        print!("{input}");
    }
    Ok(())
}
