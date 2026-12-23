//! Results recorded while the VM had a second implementation, the tree-walking
//! one, and both agreed on every one of them. A program is found by its hash.
//!
//! `FLUX_BLESS=1 cargo test -p flux_cli` records what the VM gives now: only
//! for a new or changed test program, or an intended change of behavior.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

type Entries = BTreeMap<String, String>;

pub struct Recorded {
    file: &'static str,
    entries: OnceLock<Mutex<Entries>>,
}

/// FNV-1a: the same on every platform and Rust version.
fn hash(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    format!("{hash:016x}")
}

impl Recorded {
    pub const fn new(file: &'static str) -> Self {
        Self {
            file,
            entries: OnceLock::new(),
        }
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/recorded")
            .join(self.file)
    }

    fn read(&self) -> Entries {
        let text = std::fs::read_to_string(self.path()).unwrap_or_default();
        let entry = |line: &str| {
            let (program, result) = line.split_once(' ')?;
            Some((program.to_string(), result.to_string()))
        };
        text.lines().filter_map(entry).collect()
    }

    /// `program` gives `result`, as recorded.
    #[allow(dead_code)]
    pub fn check(&self, program: &str, result: &str) {
        self.check_recorded(program, format!("{result:?}"), result);
    }

    /// [`Self::check`] that records only a hash: for generated programs.
    #[allow(dead_code)]
    pub fn check_hash(&self, program: &str, result: &str) {
        self.check_recorded(program, hash(result), result);
    }

    fn check_recorded(&self, program: &str, recorded: String, result: &str) {
        let entries = self.entries.get_or_init(|| Mutex::new(self.read()));
        let mut entries = entries.lock().unwrap_or_else(|e| e.into_inner());
        let key = hash(program);
        if std::env::var_os("FLUX_BLESS").is_some() {
            if entries.get(&key) != Some(&recorded) {
                entries.insert(key, recorded);
                let lines = entries.iter().map(|(k, v)| format!("{k} {v}\n"));
                std::fs::write(self.path(), lines.collect::<String>()).unwrap();
            }
            return;
        }
        let expected = entries.get(&key).cloned();
        drop(entries);
        match expected {
            None => panic!(
                "no recorded result (see tests/recorded/mod.rs) for\n{program}\nwhich gives\n{result}"
            ),
            Some(expected) => assert_eq!(expected, recorded, "\n{program}\nnow gives\n{result}"),
        }
    }
}
