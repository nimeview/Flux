//! `flux serve`: a program's page on this computer, for working on it. The
//! program is compiled again each time its page is loaded.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::web::{page_files, PageFile, WebError};

/// The page as it was last loaded: a browser asks for its other files after
/// `index.html`, and they must be of the same program.
type Last = Arc<Mutex<Vec<PageFile>>>;

/// More than any browser sends for a file from here.
const LONGEST_REQUEST: u64 = 64 * 1024;

/// Takes the port, on this computer only. Port 0 is any free one.
pub fn listen(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
}

/// Gives out the page of the program at `entry` until the process ends.
pub fn serve(entry: &Path, listener: TcpListener) {
    let last = Last::default();
    for stream in listener.incoming().flatten() {
        // A browser opens connections it may not use at once; each waits
        // on its own.
        let (entry, last) = (entry.to_path_buf(), Arc::clone(&last));
        std::thread::spawn(move || {
            let _ = answer(stream, &entry, &last);
        });
    }
}

fn answer(stream: TcpStream, entry: &Path, last: &Last) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut lines = BufReader::new(stream.try_clone()?.take(LONGEST_REQUEST)).lines();
    let request = lines.next().unwrap_or_else(|| Ok(String::new()))?;
    let mut host = String::new();
    loop {
        match lines.next() {
            Some(line) => {
                let line = line?;
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("host") {
                        host = value.trim().to_string();
                    }
                }
            }
            // The other side left, or the request is too long.
            None => return Ok(()),
        }
    }
    let mut words = request.split(' ');
    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let reply = if !is_local(&host) {
        // A site open in the same browser must not read this one under a
        // name of its own.
        Reply::text(403, "this server is for this computer only")
    } else if !matches!(method, "GET" | "HEAD") {
        Reply::text(405, "only GET and HEAD work here")
    } else {
        let path = target.split(['?', '#']).next().unwrap_or("");
        file(path, entry, last)
    };
    reply.send(stream, method == "HEAD")
}

/// Whether a `Host` header names this computer.
fn is_local(host: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(name, _port)| name);
    matches!(name, "127.0.0.1" | "localhost")
}

fn file(path: &str, entry: &Path, last: &Last) -> Reply {
    let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
    let name = match path {
        "/" | "/index.html" => {
            match page_files(entry) {
                Ok(files) => *last = files,
                Err(WebError::Program) => {
                    return Reply::text(500, "The program has errors: see the terminal.")
                }
                Err(WebError::Other(message)) => {
                    eprintln!("error: {message}");
                    return Reply::text(500, &message);
                }
            }
            "index.html"
        }
        path => path.trim_start_matches('/'),
    };
    match last.iter().find(|file| file.name == name) {
        Some(file) => Reply {
            status: 200,
            kind: kind(file.name),
            content: file.content.clone(),
        },
        None => Reply::text(404, "there is no such file on the page"),
    }
}

fn kind(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

struct Reply {
    status: u16,
    kind: &'static str,
    content: Vec<u8>,
}

impl Reply {
    fn text(status: u16, text: &str) -> Reply {
        Reply {
            status,
            kind: "text/plain; charset=utf-8",
            content: text.as_bytes().to_vec(),
        }
    }

    fn send(&self, mut stream: TcpStream, head_only: bool) -> io::Result<()> {
        let reason = match self.status {
            200 => "OK",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            _ => "Internal Server Error",
        };
        write!(
            stream,
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Connection: close\r\n\r\n",
            self.status,
            self.kind,
            self.content.len()
        )?;
        if !head_only {
            stream.write_all(&self.content)?;
        }
        stream.flush()
    }
}
