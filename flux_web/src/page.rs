//! A program running on a page.

use std::time::Duration;

use flux_runtime::{ExecutionMode, Executor, Host, NodeKind};
use flux_std::platform::{self, Stream};

use crate::dom::{self, Change, Dom};

/// A program and whether it still runs. A runtime error, `stop()`, or a bad
/// result of `main` ends it; nothing runs after that.
pub struct Page {
    executor: Executor,
    /// The exit status `flux run` would give so far.
    status: i32,
    error: Option<String>,
    /// The program's `page` as the browser shows it.
    dom: Dom,
    /// What the browser has yet to change.
    changes: Vec<Change>,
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
            dom: Dom::default(),
            changes: Vec::new(),
        })
    }

    /// Runs `main`, if the program has one.
    pub fn start(&mut self) {
        self.run_main();
        self.draw();
    }

    fn run_main(&mut self) {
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
        self.after_events();
    }

    /// The element `id` was pressed: sends the event of its action.
    pub fn click(&mut self, id: u32) {
        if !self.runs() {
            return;
        }
        // One pressed just before it went away has none.
        if let Some(action) = self.dom.click(id) {
            self.executor.send_action(&action);
            self.after_events();
        }
    }

    /// The text of the field `id` changed: sends the event of its action.
    pub fn input(&mut self, id: u32, text: &str) {
        if !self.runs() {
            return;
        }
        if let Some(action) = self.dom.input(id) {
            self.executor.send_text_action(&action, text);
            self.after_events();
        }
    }

    fn after_events(&mut self) {
        if let Some(err) = self.executor.runtime_error() {
            let message = format!("{err:#}");
            self.fail(&message);
        }
        self.draw();
    }

    /// Finds what differs between the program's page and the one shown. A
    /// failed program's stays as it was.
    fn draw(&mut self) {
        if self.error.is_some() {
            return;
        }
        if let Some(page) = self.executor.get_value("page") {
            self.dom.show(&page, &mut self.changes);
            for warning in self.dom.warnings.drain(..) {
                platform::write(Stream::Err, &format!("warning: {warning}\n"));
            }
        }
    }

    /// The changes since the last call, for `js/flux.js`; none when empty.
    pub fn take_changes(&mut self) -> String {
        if self.changes.is_empty() {
            return String::new();
        }
        dom::to_json(&std::mem::take(&mut self.changes))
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

    /// The number of the element made last.
    fn last_element(changes: &str) -> u32 {
        let at = changes.rfind("[\"new\",").expect("an element") + 7;
        let number: String = changes[at..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        number.parse().unwrap()
    }

    const COUNTER: &str = "import web { Element, button }\nimport time { stop }\n\
        event Add(k: Int)\nlet mut n = 0\n\
        on Add(k) { n = 10 / (4 - n - k) }\non Add(k) { if k == 9 { stop() } }\n";

    #[test]
    fn clicks_send_their_events() {
        let mut page = page(&format!(
            "{COUNTER}derived page: Element = button(\"{{n}}\", Add(n + 2))\n"
        ))
        .unwrap();
        page.start();
        let first = page.take_changes();
        assert!(first.contains(r#"["text",1,"0"]"#), "{first}");
        let button = last_element(&first);
        page.click(button + 1);
        assert_eq!(page.take_changes(), "", "no such element");
        page.click(button);
        assert_eq!(page.take_changes(), r#"[["text",1,"5"]]"#);
        // The action has the new value: 10 / (4 - 5 - 7) is -1.
        page.click(button);
        assert_eq!(page.take_changes(), r#"[["text",1,"-1"]]"#);
        // 10 / (4 + 1 - 1) is 2, then 10 / (4 - 2 - 4) is -5.
        page.click(button);
        page.click(button);
        assert_eq!(value(&page, "n"), Some(-5));
        assert!(page.runs());
    }

    #[test]
    fn a_failure_and_stop_end_the_clicks() {
        for (k, status) in [(4, 1), (9, 0)] {
            let mut page = page(&format!(
                "{COUNTER}derived page: Element = button(\"{{n}}\", Add({k}))\n"
            ))
            .unwrap();
            page.start();
            let button = last_element(&page.take_changes());
            page.click(button);
            assert_eq!((page.runs(), page.status()), (false, status));
            let changes = page.take_changes();
            assert_eq!(changes.is_empty(), status == 1, "a failure leaves the page");
            page.click(button);
            assert_eq!(page.take_changes(), "");
        }
    }

    /// A component's action goes to the instance that made it, and does not
    /// keep it: once gone, its button does nothing.
    #[test]
    fn a_components_action_goes_to_its_instance() {
        let mut page = page(
            "import web { Element, Action, column, button }\n\
             live fn Item(id: Int) {\n    pub let mut n = 0\n    event Add()\n\
             \x20   on Add() { n = n + 1 }\n\
             \x20   pub derived view: Element = button(\"{id}: {n}\", Add())\n}\n\
             event Drop()\nlet mut items = [Item(1), Item(2)]\non Drop() { items = [] }\n\
             derived total = items.map(|i| i.n).reduce(0, |a, b| a + b)\n\
             derived page: Element = column([button(\"{total}\", Drop()), column(items.map(|i| i.view))])\n",
        )
        .unwrap();
        page.start();
        let last = last_element(&page.take_changes());
        page.click(last);
        let changes = page.take_changes();
        assert!(
            changes.contains(&format!("[\"text\",{last},\"2: 1\"]")),
            "{changes}"
        );
        assert!(!changes.contains("1: "), "{changes}");
        page.click(2);
        assert_eq!(value(&page, "total"), Some(0));
        page.click(last);
        assert!(page.runs());
    }

    #[test]
    fn a_field_sends_its_text() {
        let mut page = page(
            "import web { Element, column, input }\nimport time { stop }\n\
             event Edit(row: Int, value: String)\nlet mut rows = [\"a\", \"b\"]\n\
             on Edit(row, value) { rows[row] = value.to_upper()\n if value == \"\" { stop() } }\n\
             derived page: Element = column(range(2).map(|i| input(rows[i], Edit(i))))\n\
             import collections { range }\n",
        )
        .unwrap();
        page.start();
        let first = page.take_changes();
        assert!(
            first.contains(r#"["set",3,"value","b"],["input",3,true]"#),
            "{first}"
        );
        page.input(3, "bé\"");
        assert_eq!(page.take_changes(), r#"[["set",3,"value","BÉ\""]]"#);
        page.input(1, "x");
        page.click(3);
        assert_eq!(page.take_changes(), "", "the column has no text action");
        page.input(3, "");
        assert_eq!(page.take_changes(), r#"[["set",3,"value",""]]"#);
        page.input(3, "after stop");
        assert_eq!(page.take_changes(), "");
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
