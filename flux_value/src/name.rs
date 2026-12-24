//! Names of types, variants, and fields, each kept once.
//!
//! A program has few names, and values refer to them all the time, so a name
//! is a pointer to its only copy: comparing two is comparing pointers, and
//! copying one touches no counter. They are never freed.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A type's, variant's, or field's name.
#[derive(Clone, Copy)]
pub struct Name(&'static String);

impl Name {
    /// What tells this name from every other: where it is kept.
    pub fn address(self) -> usize {
        std::ptr::from_ref(self.0) as usize
    }
}

impl From<&str> for Name {
    fn from(name: &str) -> Self {
        static NAMES: LazyLock<Mutex<HashMap<&'static str, Name>>> = LazyLock::new(Mutex::default);
        let mut names = lock(&NAMES);
        if let Some(known) = names.get(name) {
            return *known;
        }
        let kept: &'static String = Box::leak(Box::new(name.to_string()));
        names.insert(kept, Self(kept));
        Self(kept)
    }
}

impl From<String> for Name {
    fn from(name: String) -> Self {
        name.as_str().into()
    }
}

impl Deref for Name {
    type Target = str;
    fn deref(&self) -> &str {
        self.0
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        self.0
    }
}

impl PartialEq for Name {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for Name {}

impl std::hash::Hash for Name {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(self.0, state);
    }
}

/// By text.
impl Ord for Name {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (**self).cmp(&**other)
    }
}

impl PartialOrd for Name {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Debug for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&**self, f)
    }
}

impl serde::Serialize for Name {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Name {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        <String as serde::Deserialize>::deserialize(d).map(Self::from)
    }
}

/// The field names of a type, sorted, each once: also kept once, so that all
/// values of a type share one list.
#[derive(Debug, Clone, Copy)]
pub struct Names(&'static Vec<Name>);

impl Names {
    /// The list of `names`, which are sorted and distinct.
    pub fn new(names: &[Name]) -> Self {
        static LISTS: LazyLock<Mutex<HashMap<&'static [Name], Names>>> =
            LazyLock::new(Mutex::default);
        debug_assert!(names.windows(2).all(|w| w[0] < w[1]));
        let mut lists = lock(&LISTS);
        if let Some(known) = lists.get(names) {
            return *known;
        }
        let kept: &'static Vec<Name> = Box::leak(Box::new(names.to_vec()));
        lists.insert(kept, Self(kept));
        Self(kept)
    }

    /// What tells this list from every other: where it is kept.
    pub fn address(self) -> usize {
        std::ptr::from_ref(self.0) as usize
    }

    /// Where `name` is. `hint` is looked at first.
    #[inline]
    pub fn position(self, name: Name, hint: usize) -> Option<usize> {
        if self.0.get(hint) == Some(&name) {
            return Some(hint);
        }
        self.0.iter().position(|n| *n == name)
    }
}

impl Default for Names {
    fn default() -> Self {
        static EMPTY: LazyLock<Names> = LazyLock::new(|| Names::new(&[]));
        *EMPTY
    }
}

impl Deref for Names {
    type Target = [Name];
    fn deref(&self) -> &[Name] {
        self.0
    }
}

impl PartialEq for Names {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}
