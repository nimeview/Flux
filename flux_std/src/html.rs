//! What a page may contain: nothing that runs code the program did not mean.

use flux_value::ArithError;

/// Elements that run or load code, or change how the whole page is read.
const ELEMENTS: &[&str] = &[
    "script", "style", "iframe", "object", "embed", "base", "meta", "link",
];

/// Attributes whose value a browser goes to or loads.
const URLS: &[&str] = &["href", "src", "action", "formaction", "poster"];

/// `name` if it is a name as HTML writes it, in lower case.
fn plain(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn refused(what: &str, name: &str) -> ArithError {
    crate::set_failure_detail(format!("{what} `{name}`"));
    ArithError::NotOnPage
}

/// Refuses an element that could run code, or a name HTML does not have.
pub fn check_element(tag: &str) -> Result<(), ArithError> {
    if plain(tag) && !ELEMENTS.contains(&tag) {
        Ok(())
    } else {
        Err(refused("element", tag))
    }
}

/// Refuses an attribute that could run code, or a name HTML does not have.
pub fn check_attribute(name: &str) -> Result<(), ArithError> {
    if plain(name) && !name.starts_with("on") && name != "srcdoc" {
        Ok(())
    } else {
        Err(refused("attribute", name))
    }
}

/// Whether attribute `name` of element `tag` may have this value: anything,
/// unless the browser takes it as an address. Then it is a relative one or
/// one of `http`, `https`, and `mailto`; a picture may be `data:image/`.
pub fn allowed_value(tag: &str, name: &str, value: &str) -> bool {
    if !URLS.contains(&name) {
        return true;
    }
    // Browsers skip these, so `java\nscript:` is `javascript:`.
    let url: String = value
        .chars()
        .filter(|c| !c.is_control() && *c != ' ')
        .collect::<String>()
        .to_ascii_lowercase();
    let scheme = match url.find([':', '/', '?', '#']) {
        Some(at) if url[at..].starts_with(':') => &url[..at],
        _ => return true,
    };
    matches!(scheme, "http" | "https" | "mailto")
        || (tag == "img" && name == "src" && url.starts_with("data:image/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_run_code_are_refused() {
        for tag in ["div", "h1", "my-part", "svg"] {
            assert!(check_element(tag).is_ok(), "{tag}");
        }
        for tag in [
            "script",
            "SCRIPT",
            "Script",
            "iframe",
            "",
            "a b",
            "1",
            "svg:script",
            "ſcript",
        ] {
            assert!(check_element(tag).is_err(), "{tag}");
        }
        for name in ["class", "aria-label", "data-n", "open"] {
            assert!(check_attribute(name).is_ok(), "{name}");
        }
        for name in [
            "onclick",
            "ONCLICK",
            "onx",
            "srcdoc",
            "",
            "a=b",
            "xlink:href",
        ] {
            assert!(check_attribute(name).is_err(), "{name}");
        }
        crate::take_failure_detail();
    }

    #[test]
    fn addresses_that_run_code_are_refused() {
        for url in [
            "",
            "a",
            "/a:b",
            "a/b:c",
            "?q=a:b",
            "#a:b",
            "//site/x",
            "https://a.b",
            "HTTP://a",
            "mailto:a@b",
        ] {
            assert!(allowed_value("a", "href", url), "{url}");
        }
        for url in [
            "javascript:x",
            " JavaScript:x",
            "java\nscript:x",
            "\u{1}javascript:x",
            "javascript\t:x",
            "data:text/html,x",
            "data:image/png,x",
            "vbscript:x",
            "blob:x",
            "file:///x",
        ] {
            for name in URLS {
                assert!(!allowed_value("a", name, url), "{name} {url:?}");
            }
            assert!(allowed_value("a", "title", url));
        }
        assert!(allowed_value("img", "src", "data:image/png;base64,AA"));
        assert!(!allowed_value("img", "src", "data:text/html,x"));
    }
}
