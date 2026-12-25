//! Programs for the browser: `flux build --target web` writes a folder that
//! any server of files can give out, and `flux serve` (see [`crate::serve`])
//! gives the same files from memory.

use std::fs;
use std::path::{Path, PathBuf};

use flux_driver::WEB_RUNTIME_MARK;

use crate::output::{report_failure, report_warnings};

/// The file that runs programs in a browser, as `scripts/build-web.sh`
/// makes it.
pub const RUNTIME_FILE: &str = "flux_web.wasm";

const SCRIPT: &str = include_str!("../../flux_web/js/flux.js");

/// A file of a page.
pub struct PageFile {
    pub name: &'static str,
    pub content: Vec<u8>,
}

/// Why there is no page.
#[derive(Debug)]
pub enum WebError {
    /// The program has errors, which have been printed.
    Program,
    Other(String),
}

fn other(message: impl Into<String>) -> WebError {
    WebError::Other(message.into())
}

/// Compiles the program at `entry` for a browser and puts its page together.
/// A `style.css` and an `index.html` beside the program become part of it.
pub fn page_files(entry: &Path) -> Result<Vec<PageFile>, WebError> {
    let previous = flux_std::target();
    flux_std::set_target(flux_std::Target::Web);
    let built = flux_driver::build_file(entry);
    flux_std::set_target(previous);
    let mut built = built.map_err(|failed| {
        let _ = report_failure(failed.source(), &failed.sources, &failed.diagnostics);
        WebError::Program
    })?;
    let _ = report_warnings(&built.source, &built.sources, &built.warnings);
    shorten_paths(&mut built.program.source_map.files);

    let beside = |name: &str| read_if_there(&program_dir(entry).join(name));
    let style = beside("style.css")?;
    let index = match beside("index.html")? {
        Some(own) => own,
        None => index_html(&title(entry), style.is_some()).into_bytes(),
    };
    let mut files = vec![
        PageFile {
            name: "index.html",
            content: index,
        },
        PageFile {
            name: "flux.js",
            content: SCRIPT.as_bytes().to_vec(),
        },
        PageFile {
            name: RUNTIME_FILE,
            content: runtime()?,
        },
        PageFile {
            name: "app.flxc",
            content: flux_driver::serialize_program(&built.program),
        },
    ];
    files.extend(style.map(|content| PageFile {
        name: "style.css",
        content,
    }));
    Ok(files)
}

/// Leaves out of the sources' paths the folders they all share: traces need
/// them no further, and a page must not tell where on whose computer it was
/// built.
fn shorten_paths(files: &mut [(u32, String, Vec<u32>)]) {
    let folders = |path: &str| -> Vec<_> {
        let parent = Path::new(path).parent().unwrap_or(Path::new(""));
        parent
            .components()
            .map(|c| c.as_os_str().to_owned())
            .collect()
    };
    // The library's own files are in no folder.
    let on_disk = |path: &str| Path::new(path).is_absolute();
    let mut files: Vec<&mut String> = files
        .iter_mut()
        .map(|(_, path, _)| path)
        .filter(|path| on_disk(path))
        .collect();
    let shared = files.iter().map(|path| folders(path)).reduce(|a, b| {
        let same = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
        a[..same].to_vec()
    });
    let shared = shared.map_or(0, |folders| folders.len());
    for path in &mut files {
        let rest: PathBuf = Path::new(path.as_str()).components().skip(shared).collect();
        **path = rest.to_string_lossy().into_owned();
    }
}

/// Writes the page of the program at `entry` into `out`. Files there with
/// the names of the page's are replaced; others stay.
pub fn build(entry: &Path, out: &Path) -> Result<(), WebError> {
    // The program's own `index.html` and `style.css` would be written over.
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same(program_dir(entry), out) {
        return Err(other(format!(
            "`{}` is the program's own folder; name another one with `--out`",
            out.display()
        )));
    }
    let files = page_files(entry)?;
    let failed = |path: &Path, e| other(format!("cannot write {}: {e}", path.display()));
    fs::create_dir_all(out).map_err(|e| failed(out, e))?;
    for file in &files {
        let path = out.join(file.name);
        fs::write(&path, &file.content).map_err(|e| failed(&path, e))?;
    }
    Ok(())
}

fn program_dir(entry: &Path) -> &Path {
    match entry.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

fn read_if_there(path: &Path) -> Result<Option<Vec<u8>>, WebError> {
    match fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(other(format!("cannot read {}: {e}", path.display()))),
    }
}

/// `flux_web.wasm`: the file `FLUX_WEB_RUNTIME` names, or the one beside the
/// `flux` program.
fn runtime() -> Result<Vec<u8>, WebError> {
    let path = match std::env::var_os("FLUX_WEB_RUNTIME") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .map_err(|e| other(format!("cannot find the `flux` program's folder: {e}")))?
            .with_file_name(RUNTIME_FILE),
    };
    const HOW: &str = "build it with `scripts/build-web.sh` in Flux's sources, \
                       or name it in FLUX_WEB_RUNTIME";
    let content = read_if_there(&path)?.ok_or_else(|| {
        other(format!(
            "programs run in a browser on `{RUNTIME_FILE}`, and there is no {}: {HOW}",
            path.display()
        ))
    })?;
    let mark = WEB_RUNTIME_MARK.as_bytes();
    if !content.windows(mark.len()).any(|part| part == mark) {
        return Err(other(format!(
            "{} is of another version than this `flux`: {HOW}",
            path.display()
        )));
    }
    Ok(content)
}

/// The page's title: the program's file, or its folder for a `main.fl`.
fn title(entry: &Path) -> String {
    let full = entry.canonicalize().unwrap_or_else(|_| entry.to_path_buf());
    let stem = full.file_stem().unwrap_or_default();
    let name = match full.parent().and_then(Path::file_name) {
        Some(folder) if stem == "main" => folder,
        _ => stem,
    };
    name.to_string_lossy().into_owned()
}

fn index_html(title: &str, has_style: bool) -> String {
    let title = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let style = if has_style {
        "<link rel=\"stylesheet\" href=\"style.css\">\n"
    } else {
        ""
    };
    // Browsers load no script like this from a file opened by itself.
    format!(
        "<!doctype html>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title}</title>\n\
         {style}\
         <body>\n\
         <script type=\"module\" src=\"flux.js\" onerror=\"document.body.textContent = \
         'This page needs a server: run `flux serve`, or put its folder on one.'\"></script>\n"
    )
}
