//! A program running on a page.

use std::time::Duration;

use flux_runtime::{ExecutionMode, Executor, Host, NodeKind};
use flux_std::platform::{self, Stream};

/// A program and whether it still runs. A runtime error, `stop()`, or a bad
/// result of `main` ends it; nothing runs after that.
pub struct Page {
    executor: Executor,
    /// The exit status `flux run` would give so far.
    status: i32,
    error: Option<String>,
}

impl Page {
    /// Loads what `flux_driver::serialize_program` wrote and starts its
    /// modules. The error is a message to show.
    pub fn load(program: &[u8]) -> Result<Page, String> {
        let program = flux_driver::deserialize_program(program)
            .ok_or("the program was built by another version of Flux: build it again")?;
        let executor = Executor::with_host(program, ExecutionMode::Vm, Host::new())
            .map_err(|err| format!("{err:#}"))?;
        Ok(Page {
            executor,
            status: 0,
            error: None,
        })
    }

    /// Runs `main`, if the program has one.
    pub fn start(&mut self) {
        if self.executor.function_arity("main") != Some(0) {
            return;
        }
        match self.executor.call("main", &[]) {
            Ok(value) => match flux_driver::exit_status(&value) {
                Ok(status) => self.status = status,
                Err(message) => self.fail(&message),
            },
            Err(err) => self.fail(&format!("{err:#}")),
        }
    }

    /// Whether events and timers still do anything.
    pub fn runs(&self) -> bool {
        self.executor.runtime_error().is_none() && !self.executor.stopped()
    }

    pub fn status(&self) -> i32 {
        self.status
    }

    /// The failure that ended the program.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// How long until [`Page::run_timers`] has something to do.
    pub fn next_timer_in(&self) -> Option<Duration> {
        self.executor.next_timer_in().filter(|_| self.runs())
    }

    /// Sends the events of the timers that are due.
    pub fn run_timers(&mut self) {
        if !self.runs() {
            return;
        }
        self.executor.run_due_timers();
        if let Some(err) = self.executor.runtime_error() {
            let message = format!("{err:#}");
            self.fail(&message);
        }
    }

    /// The module's values, as `flux run` prints them for a program without
    /// `main`.
    pub fn bindings(&self) -> String {
        let mut out = String::new();
        for node in &self.executor.graph.nodes {
            if matches!(node.kind, NodeKind::Source | NodeKind::Derived { .. }) {
                out += &format!("{} = {}\n", node.name, node.value.display_string());
            }
        }
        out
    }

    fn fail(&mut self, message: &str) {
        self.status = 1;
        self.error = Some(message.to_string());
        platform::write(Stream::Err, &format!("error: {message}\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(source: &str) -> Result<Page, String> {
        let dir = std::env::temp_dir().join(format!(
            "flux-web-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("app.fl");
        std::fs::write(&file, source).unwrap();
        let built = flux_driver::build_file(&file)
            .unwrap_or_else(|failed| panic!("{:?}", failed.diagnostics.errors));
        std::fs::remove_dir_all(&dir).unwrap();
        Page::load(&flux_driver::serialize_program(&built.program))
    }

    fn value(page: &Page, name: &str) -> Option<i64> {
        page.executor.get_value(name).and_then(|v| v.as_int())
    }

    #[test]
    fn main_then_timers() {
        let mut page = page(
            "import time { every, stop }\nevent Tick()\nlet mut n = 0\n\
             on Tick() { n = n + 1\n if n == 3 { stop() } }\n\
             fn main() -> Int { every(1, Tick())\n 7 }\n",
        )
        .unwrap();
        assert_eq!(page.next_timer_in(), None, "main has not run");
        page.start();
        assert_eq!(page.status(), 7);
        while let Some(wait) = page.next_timer_in() {
            std::thread::sleep(wait);
            page.run_timers();
        }
        assert!(!page.runs());
        assert_eq!(value(&page, "n"), Some(3));
        assert_eq!(page.bindings(), "n = 3\n");
    }

    #[test]
    fn an_error_ends_the_program() {
        let mut page = page(
            "import time { every }\nevent Tick()\nlet mut n = 0\n\
             on Tick() { n = n + 1 / (1 - n) }\n\
             fn main() { every(1, Tick()) }\n",
        )
        .unwrap();
        page.start();
        while let Some(wait) = page.next_timer_in() {
            std::thread::sleep(wait);
            page.run_timers();
        }
        assert!(!page.runs());
        assert_eq!((page.status(), value(&page, "n")), (1, Some(1)));
        assert!(page.error().unwrap().contains("division by zero"));
    }

    #[test]
    fn programs_that_cannot_start_say_why() {
        let old = Page::load(b"not a program").err().unwrap();
        assert!(old.contains("another version"), "{old}");
        let failed = page("let xs = [1]\nlet x = xs[1]\n").err().unwrap();
        assert!(failed.contains("index out of bounds"), "{failed}");
    }
}
