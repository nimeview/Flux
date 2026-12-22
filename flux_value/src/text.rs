//! The text of a `String` value.

use std::ops::Deref;
use std::sync::Arc;

/// Bytes kept beside the reference count: a text up to this long is one
/// allocation.
const INLINE: usize = 24;

type Bytes = smallvec::SmallVec<[u8; INLINE]>;

/// Shared and copied on write, like an array: reading a variable or using a
/// text as a map key does not copy it.
///
/// The bytes are always UTF-8: they come only from whole `str`s.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Text(Arc<Bytes>);

impl Text {
    /// What `value` displays as.
    pub fn of(value: impl std::fmt::Display) -> Self {
        struct Out(Bytes);
        impl std::fmt::Write for Out {
            fn write_str(&mut self, text: &str) -> std::fmt::Result {
                self.0.extend_from_slice(text.as_bytes());
                Ok(())
            }
        }
        let mut out = Out(Bytes::new());
        // Writing to memory does not fail.
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{value}"));
        Self(Arc::new(out.0))
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        // SAFETY: the bytes are UTF-8, see the type.
        unsafe { std::str::from_utf8_unchecked(&self.0) }
    }

    /// Appends in place, unless another value holds the text too.
    pub fn push_str(&mut self, more: &str) {
        if let Some(own) = Arc::get_mut(&mut self.0) {
            own.extend_from_slice(more.as_bytes());
            return;
        }
        let mut own = Bytes::with_capacity(self.len() + more.len());
        own.extend_from_slice(self.as_bytes());
        own.extend_from_slice(more.as_bytes());
        self.0 = Arc::new(own);
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        if text.len() <= INLINE {
            return text.as_str().into();
        }
        Self(Arc::new(Bytes::from_vec(text.into_bytes())))
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self(Arc::new(Bytes::from_slice(text.as_bytes())))
    }
}

impl Deref for Text {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self
    }
}

impl std::fmt::Debug for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::fmt::Display for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.as_str(), f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_keeps_its_text() {
        for start in [
            "",
            "кот",
            "x".repeat(INLINE).as_str(),
            "ж".repeat(40).as_str(),
        ] {
            let kept = Text::from(start);
            let mut grown = kept.clone();
            grown.push_str("é");
            grown.push_str("é");
            assert_eq!(kept.as_str(), start);
            assert_eq!(grown.as_str(), format!("{start}éé"));
            assert_eq!(Text::from(start.to_string()), kept);
            assert_eq!(Text::of(start), kept);
        }
        assert_eq!(Text::of(i64::MIN).as_str(), "-9223372036854775808");
        assert!(Text::from("ab") < Text::from("b") && Text::from("a") < Text::from("ab"));
    }
}
