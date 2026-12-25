//! `flux build --target web` and `flux serve`, through the real `flux`
//! binary. The runtime is a stand-in with the mark `flux` looks for; what
//! the real one does is checked by `scripts/check-web.sh`.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

struct Project {
    dir: tempfile::TempDir,
    runtime: PathBuf,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Project {
        let dir = tempfile::tempdir().unwrap();
        let project = Project {
            runtime: dir.path().join("runtime.wasm"),
            dir,
        };
        let content = format!("..{}..", flux_driver::WEB_RUNTIME_MARK);
        fs::write(&project.runtime, content).unwrap();
        for (name, content) in files {
            project.write(name, content);
        }
        project
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str], cwd: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_flux"));
        command
            .args(args)
            .current_dir(self.path(cwd))
            .env("FLUX_WEB_RUNTIME", &self.runtime);
        command
    }

    fn flux(&self, args: &[&str]) -> Output {
        self.command(args, "").output().unwrap()
    }

    fn fails(&self, args: &[&str], message: &str) {
        let output = self.flux(args);
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {err}");
        assert!(err.contains(message), "{args:?}: {err}");
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

const HELLO: &str = "import io { println }\n\nfn main() {\n    println(\"hello\")\n}\n";

#[test]
fn build_writes_the_page_and_leaves_other_files() {
    let project = Project::new(&[("a <b>.fl", HELLO), ("dist/cat.png", "cat")]);
    let output = project.flux(&["build", "--target", "web", "a <b>.fl"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "built dist\n");
    let dist = project.path("dist");
    assert_eq!(
        names(&dist),
        [
            "app.flxc",
            "cat.png",
            "flux.js",
            "flux_web.wasm",
            "index.html"
        ]
    );
    let index = fs::read_to_string(dist.join("index.html")).unwrap();
    assert!(index.contains("<title>a &lt;b&gt;</title>"), "{index}");
    assert!(!index.contains("style.css"), "{index}");
    let program = fs::read(dist.join("app.flxc")).unwrap();
    assert!(flux_driver::deserialize_program(&program).is_some());

    // With a style of its own; built again over the last one.
    project.write("style.css", "p {}");
    assert!(project
        .flux(&["build", "--target", "web", "a <b>.fl"])
        .status
        .success());
    let index = fs::read_to_string(dist.join("index.html")).unwrap();
    assert!(index.contains("href=\"style.css\""), "{index}");
    assert_eq!(fs::read_to_string(dist.join("style.css")).unwrap(), "p {}");
    // And with a page of its own.
    project.write("index.html", "mine");
    assert!(project
        .flux(&["build", "--target", "web", "a <b>.fl", "--out", "x/y"])
        .status
        .success());
    assert_eq!(
        fs::read_to_string(project.path("x/y/index.html")).unwrap(),
        "mine"
    );
}

/// A page tells nobody where it was built.
#[test]
fn a_built_program_has_no_full_paths() {
    let project = Project::new(&[
        ("app/flux.toml", "[package]\nname = \"app\"\nentry = \"src/main.fl\"\n\n[dependencies]\nshapes = { path = \"../shapes\" }\n"),
        ("app/src/main.fl", "import shapes { area }\nimport web { Element, text }\n\nderived page: Element = text(\"{area(2)}\")\n"),
        ("shapes/flux.toml", "[package]\nname = \"shapes\"\nentry = \"lib.fl\"\n"),
        ("shapes/lib.fl", "pub fn area(n: Int) -> Int {\n    n * n\n}\n"),
        ("app/src/deep/x", ""),
    ]);
    // The folder is written beside `flux.toml`, from anywhere in the project.
    let output = project
        .command(&["build", "--target", "web"], "app/src/deep")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let program = fs::read(project.path("app/dist/app.flxc")).unwrap();
    let program = flux_driver::deserialize_program(&program).unwrap();
    let mut paths: Vec<_> = program.source_map.files.iter().map(|f| &f.1).collect();
    paths.sort();
    assert_eq!(paths, ["<flux>/web.fl", "app/src/main.fl", "shapes/lib.fl"]);
}

#[test]
fn build_refuses_what_would_not_work() {
    let files = "import fs { list_dir }\n\nfn main() {\n    let _x = list_dir(\".\")\n}\n";
    let project = Project::new(&[
        ("main.fl", HELLO),
        ("files.fl", files),
        (
            "ask.fl",
            "extern fn ask() -> Int\n\nfn main() {\n    let _x = ask()\n}\n",
        ),
        ("index.html", "mine"),
        (
            "no_page.fl",
            "import web { text }\n\nlet _x = text(\"a\")\n",
        ),
        ("number.fl", "import web { text }\n\nderived page = 5\n"),
    ]);
    let build = |rest: &[&'static str]| [&["build", "--target", "web"], rest].concat();
    project.fails(&build(&["main.fl", "--out", "."]), "own folder");
    assert_eq!(
        fs::read_to_string(project.path("index.html")).unwrap(),
        "mine"
    );
    project.fails(&build(&["files.fl"]), "not available on target `web`");
    project.fails(&build(&["ask.fl"]), "does not provide `ask`");
    project.fails(&build(&["nowhere.fl"]), "nowhere.fl");
    project.fails(&build(&["no_page.fl"]), "found `no page`");
    project.fails(
        &build(&["number.fl"]),
        "expected `page: Element`, found `Int`",
    );
    project.fails(&["build", "--target", "cli", "main.fl"], "`web` only");

    fs::write(&project.runtime, "flux-web-runtime 0.0.1;").unwrap();
    project.fails(&build(&["main.fl"]), "another version");
    fs::remove_file(&project.runtime).unwrap();
    project.fails(&build(&["main.fl"]), "scripts/build-web.sh");
    assert!(!project.path("dist").exists(), "nothing was written");
}

struct Server(Child, u16);

impl Server {
    fn start(project: &Project) -> Server {
        let mut child = project
            .command(&["serve", "main.fl", "--port", "0"], "")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line
            .trim_start_matches("http://127.0.0.1:")
            .split('/')
            .next()
            .and_then(|port| port.parse().ok());
        Server(child, port.unwrap_or_else(|| panic!("{line}")))
    }

    fn ask(&self, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.1)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        String::from_utf8_lossy(&reply).into_owned()
    }

    fn get(&self, path: &str) -> String {
        self.ask(&format!("GET {path} HTTP/1.1\r\nHost: localhost:1\r\n\r\n"))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn serve_gives_the_page_and_follows_the_program() {
    let project = Project::new(&[("main.fl", HELLO), ("secret.txt", "secret")]);
    let server = Server::start(&project);
    // A connection a browser opened ahead and does not use holds up nobody.
    let _idle = TcpStream::connect(("127.0.0.1", server.1)).unwrap();

    let index = server.get("/?x=1");
    assert!(index.starts_with("HTTP/1.1 200 OK\r\n"), "{index}");
    assert!(index.contains("text/html"), "{index}");
    let wasm = server.get("/flux_web.wasm");
    assert!(wasm.contains("application/wasm"), "{wasm}");
    let program = server.get("/app.flxc");
    assert!(program.contains("hello"), "{program}");
    for path in ["/secret.txt", "/../secret.txt", "/main.fl", "//secret.txt"] {
        assert!(server.get(path).starts_with("HTTP/1.1 404"), "{path}");
    }

    // The next load has the program as it is then.
    project.write("main.fl", &HELLO.replace("hello", "changed"));
    assert!(
        server.get("/app.flxc").contains("hello"),
        "the loaded page's"
    );
    server.get("/");
    assert!(server.get("/app.flxc").contains("changed"));
    project.write("main.fl", "fn main() {");
    let broken = server.get("/");
    assert!(broken.starts_with("HTTP/1.1 500"), "{broken}");
    assert!(broken.contains("see the terminal"), "{broken}");
    project.write("main.fl", HELLO);
    assert!(server.get("/").starts_with("HTTP/1.1 200"));

    // Nothing was written, and no other site or method gets in.
    assert_eq!(
        names(project.dir.path()),
        ["main.fl", "runtime.wasm", "secret.txt"]
    );
    let head = server.ask("HEAD / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(head.starts_with("HTTP/1.1 200") && head.ends_with("\r\n\r\n"));
    let post = server.ask("POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(post.starts_with("HTTP/1.1 405"), "{post}");
    let foreign = server.ask("GET / HTTP/1.1\r\nHost: evil.example:8000\r\n\r\n");
    assert!(foreign.starts_with("HTTP/1.1 403"), "{foreign}");
}

#[test]
fn serve_says_when_the_port_is_taken() {
    let project = Project::new(&[("main.fl", HELLO)]);
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    project.fails(&["serve", "main.fl", "--port", &port], "--port");
}
