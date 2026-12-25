//! The page a browser shows, and what to change on it when the program's
//! `page` becomes another value.
//!
//! Elements are matched with the ones shown by their place among their
//! siblings of the same tag and `key`. Values are shared, so a part of the
//! page that was not made again is recognized without looking into it.

use std::collections::{HashMap, HashSet, VecDeque};

use flux_std::html::allowed_value;
use flux_value::{Map, Value};

/// A change to the page. Elements have numbers; 0 is where the page goes.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Create {
        id: u32,
        tag: String,
    },
    /// Replaces everything inside `id` with text; it has no elements then.
    Text {
        id: u32,
        text: String,
    },
    Attribute {
        id: u32,
        name: String,
        value: Option<String>,
    },
    /// Puts `id`, new or from another place, into `parent`: before the
    /// element `before`, or last.
    Place {
        id: u32,
        parent: u32,
        before: Option<u32>,
    },
    /// Takes `id` away with everything in it.
    Remove {
        id: u32,
    },
    /// Whether pressing `id` sends an event.
    Click {
        id: u32,
        on: bool,
    },
    /// Whether typing in `id` sends an event.
    Input {
        id: u32,
        on: bool,
    },
}

/// The changes as JSON: `[["new", 1, "div"], …]`.
pub fn to_json(changes: &[Change]) -> String {
    let mut out = String::from("[");
    for (i, change) in changes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let (name, id) = match change {
            Change::Create { id, .. } => ("new", id),
            Change::Text { id, .. } => ("text", id),
            Change::Attribute { id, value, .. } if value.is_some() => ("set", id),
            Change::Attribute { id, .. } => ("unset", id),
            Change::Place { id, .. } => ("put", id),
            Change::Remove { id } => ("remove", id),
            Change::Click { id, .. } => ("click", id),
            Change::Input { id, .. } => ("input", id),
        };
        out += &format!("[\"{name}\",{id}");
        match change {
            Change::Create { tag: text, .. } | Change::Text { text, .. } => {
                push_text(&mut out, text);
            }
            Change::Attribute { name, value, .. } => {
                push_text(&mut out, name);
                if let Some(value) = value {
                    push_text(&mut out, value);
                }
            }
            Change::Place { parent, before, .. } => {
                out += &format!(",{parent},{}", before.unwrap_or(0));
            }
            Change::Click { on, .. } | Change::Input { on, .. } => out += &format!(",{on}"),
            Change::Remove { .. } => {}
        }
        out.push(']');
    }
    out.push(']');
    out
}

fn push_text(out: &mut String, text: &str) {
    out.push_str(",\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => *out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The parts of an `Element` of the library module `web`.
#[derive(Clone, Copy)]
struct Parts<'a> {
    tag: &'a str,
    key: &'a str,
    text: &'a str,
    attributes: &'a Map,
    children: &'a std::rc::Rc<Vec<Value>>,
    click: Option<&'a Value>,
    typed: Option<&'a Value>,
}

/// `None` for a value that is no `Element`.
fn parts(element: &Value) -> Option<Parts<'_>> {
    let Value::UserStruct(element) = element else {
        return None;
    };
    let field = |name| element.fields.get(name);
    let text = |name| match field(name) {
        Some(Value::String(text)) => Some(text.as_str()),
        _ => None,
    };
    let action = |name| match field(name) {
        Some(Value::Option(action)) => Some(action.as_deref()),
        _ => None,
    };
    Some(Parts {
        tag: text("tag")?,
        key: text("key")?,
        text: text("text")?,
        attributes: match field("attributes")? {
            Value::Map(attributes) => attributes,
            _ => return None,
        },
        children: match field("children")? {
            Value::Array(children) => children,
            _ => return None,
        },
        click: action("click")?,
        typed: action("typed")?,
    })
}

/// Whether these are one value, not only equal ones.
fn same(a: &Value, b: &Value) -> bool {
    matches!((a, b), (Value::UserStruct(a), Value::UserStruct(b)) if std::rc::Rc::ptr_eq(a, b))
}

/// An element as shown.
struct Node {
    id: u32,
    /// The value it shows; always one that [`parts`] takes apart.
    element: Value,
    children: Vec<Node>,
}

#[derive(Default)]
pub struct Dom {
    page: Vec<Node>,
    last_id: u32,
    /// The action of each element that has one.
    clicks: HashMap<u32, Value>,
    /// The text action of each field that has one.
    inputs: HashMap<u32, Value>,
    /// What the program's author should know.
    pub warnings: Vec<String>,
}

impl Dom {
    /// Adds to `changes` what makes the page shown this one. A value that is
    /// no element, some other binding called `page`, shows nothing.
    pub fn show(&mut self, page: &Value, changes: &mut Vec<Change>) {
        if parts(page).is_none() {
            return;
        }
        let shown = std::mem::take(&mut self.page);
        self.page = self.children(0, shown, std::slice::from_ref(page), changes);
    }

    /// The action to send when `id` is pressed.
    pub fn click(&self, id: u32) -> Option<Value> {
        self.clicks.get(&id).cloned()
    }

    /// The text action to send when the text of the field `id` changes.
    pub fn input(&self, id: u32) -> Option<Value> {
        self.inputs.get(&id).cloned()
    }

    fn create(&mut self, element: &Value, changes: &mut Vec<Change>) -> Option<Node> {
        let new = parts(element)?;
        self.last_id += 1;
        let id = self.last_id;
        changes.push(Change::Create {
            id,
            tag: new.tag.to_string(),
        });
        if !new.text.is_empty() {
            changes.push(Change::Text {
                id,
                text: new.text.to_string(),
            });
        }
        self.attributes(id, new.tag, None, new.attributes, changes);
        self.set_actions(id, &new, changes);
        let children = self.children(id, Vec::new(), new.children, changes);
        Some(Node {
            id,
            element: element.clone(),
            children,
        })
    }

    /// Makes `node` show `element`, which has the same tag.
    fn update(&mut self, node: &mut Node, element: &Value, changes: &mut Vec<Change>) {
        if same(&node.element, element) {
            return;
        }
        let before = std::mem::replace(&mut node.element, element.clone());
        let (Some(old), Some(new)) = (parts(&before), parts(element)) else {
            return;
        };
        self.attributes(
            node.id,
            new.tag,
            Some(old.attributes),
            new.attributes,
            changes,
        );
        self.set_actions(node.id, &new, changes);
        // Text replaces all inside, so it goes before elements that come and
        // after those that leave. No element has both.
        let text = (old.text != new.text).then(|| Change::Text {
            id: node.id,
            text: new.text.to_string(),
        });
        let (first, last) = if new.text.is_empty() {
            (text, None)
        } else {
            (None, text)
        };
        changes.extend(first);
        if !std::rc::Rc::ptr_eq(old.children, new.children) {
            let shown = std::mem::take(&mut node.children);
            node.children = self.children(node.id, shown, new.children, changes);
        }
        changes.extend(last);
    }

    fn attributes(
        &mut self,
        id: u32,
        tag: &str,
        old: Option<&Map>,
        new: &Map,
        changes: &mut Vec<Change>,
    ) {
        fn texts(map: &Map) -> impl Iterator<Item = (&str, &str)> {
            map.iter().filter_map(|(name, value)| match (name, value) {
                (Value::String(name), Value::String(value)) => Some((&**name, &**value)),
                _ => None,
            })
        }
        let allowed = |&(name, value): &(&str, &str)| allowed_value(tag, name, value);
        let old: HashMap<&str, &str> = old.into_iter().flat_map(texts).collect();
        // Those the browser has and the new element does not.
        let mut left: std::collections::BTreeMap<_, _> =
            old.iter().map(|(n, v)| (*n, *v)).filter(allowed).collect();
        for (name, value) in texts(new) {
            if allowed(&(name, value)) {
                left.remove(name);
            }
            if old.get(name) == Some(&value) {
                continue;
            }
            if allowed(&(name, value)) {
                changes.push(Change::Attribute {
                    id,
                    name: name.to_string(),
                    value: Some(value.to_string()),
                });
            } else {
                // It may come from a visitor, so it is no error of the program.
                self.warnings.push(format!(
                    "`{name}` of `{tag}` is not set: {value:?} is not an address a page may use"
                ));
            }
        }
        changes.extend(left.into_keys().map(|name| Change::Attribute {
            id,
            name: name.to_string(),
            value: None,
        }));
    }

    fn set_actions(&mut self, id: u32, new: &Parts, changes: &mut Vec<Change>) {
        /// Whether the element has one now, if that is a change.
        fn set(actions: &mut HashMap<u32, Value>, id: u32, action: Option<&Value>) -> Option<bool> {
            let was = match action {
                Some(action) => actions.insert(id, action.clone()),
                None => actions.remove(&id),
            };
            (was.is_some() != action.is_some()).then_some(action.is_some())
        }
        let click = set(&mut self.clicks, id, new.click);
        changes.extend(click.map(|on| Change::Click { id, on }));
        let input = set(&mut self.inputs, id, new.typed);
        changes.extend(input.map(|on| Change::Input { id, on }));
    }

    /// Makes `shown`, the elements in `parent`, show `elements`.
    fn children(
        &mut self,
        parent: u32,
        shown: Vec<Node>,
        elements: &[Value],
        changes: &mut Vec<Change>,
    ) -> Vec<Node> {
        let matched = match_up(&shown, elements);
        let mut shown: Vec<Option<Node>> = shown.into_iter().map(Some).collect();
        let kept: HashSet<usize> = matched.iter().flatten().copied().collect();
        for (i, node) in shown.iter_mut().enumerate() {
            if !kept.contains(&i) {
                if let Some(node) = node.take() {
                    changes.push(Change::Remove { id: node.id });
                    self.forget(&node);
                }
            }
        }
        let stay = longest_increasing(&matched);
        let mut nodes = Vec::with_capacity(elements.len());
        let mut moves = Vec::with_capacity(elements.len());
        for (i, element) in elements.iter().enumerate() {
            let node = match matched[i].and_then(|at| shown[at].take()) {
                Some(mut node) => {
                    self.update(&mut node, element, changes);
                    Some(node)
                }
                None => self.create(element, changes),
            };
            if let Some(node) = node {
                nodes.push(node);
                moves.push(!stay.contains(&i));
            }
        }
        // From the last, so that the one each goes before is in place.
        for i in (0..nodes.len()).rev() {
            if moves[i] {
                changes.push(Change::Place {
                    id: nodes[i].id,
                    parent,
                    before: nodes.get(i + 1).map(|next| next.id),
                });
            }
        }
        nodes
    }

    fn forget(&mut self, node: &Node) {
        self.clicks.remove(&node.id);
        self.inputs.remove(&node.id);
        for child in &node.children {
            self.forget(child);
        }
    }
}

/// For each of `elements`, the one of `shown` that becomes it: the first yet
/// unused with its tag and key.
fn match_up(shown: &[Node], elements: &[Value]) -> Vec<Option<usize>> {
    fn name(element: &Value) -> Option<(&str, &str)> {
        parts(element).map(|p| (p.key, p.tag))
    }
    // Usually nothing came, left, or moved.
    let same_start = shown
        .iter()
        .zip(elements)
        .take_while(|(node, element)| {
            same(&node.element, element) || name(&node.element) == name(element)
        })
        .count();
    let mut unused: HashMap<(&str, &str), VecDeque<usize>> = HashMap::new();
    for (i, node) in shown.iter().enumerate().skip(same_start) {
        if let Some(name) = name(&node.element) {
            unused.entry(name).or_default().push_back(i);
        }
    }
    let rest = elements[same_start..]
        .iter()
        .map(|element| unused.get_mut(&name(element)?)?.pop_front());
    (0..same_start).map(Some).chain(rest).collect()
}

/// The places in `at` of the longest run of increasing numbers: the elements
/// that can stay where they are while the others move around them.
fn longest_increasing(at: &[Option<usize>]) -> HashSet<usize> {
    // `ends[n]`: where the best run of `n + 1` numbers ends.
    let mut ends: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = vec![None; at.len()];
    for (i, number) in at.iter().enumerate() {
        if number.is_none() {
            continue;
        }
        let n = ends.partition_point(|&end| at[end] < *number);
        before[i] = n.checked_sub(1).map(|n| ends[n]);
        if n == ends.len() {
            ends.push(i);
        } else {
            ends[n] = i;
        }
    }
    let mut run = HashSet::with_capacity(ends.len());
    let mut next = ends.last().copied();
    while let Some(i) = next {
        run.insert(i);
        next = before[i];
    }
    run
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page as a browser would hold it.
    #[derive(Default)]
    struct Model {
        elements: HashMap<u32, Shown>,
        /// How many elements were made and moved.
        made: usize,
        placed: usize,
    }

    #[derive(Default, Clone)]
    struct Shown {
        tag: String,
        text: String,
        attributes: std::collections::BTreeMap<String, String>,
        children: Vec<u32>,
        clicks: bool,
        inputs: bool,
    }

    impl Model {
        fn new() -> Model {
            let mut model = Model::default();
            model.elements.insert(0, Shown::default());
            model
        }

        fn at(&mut self, id: u32) -> &mut Shown {
            self.elements.get_mut(&id).expect("an element of the page")
        }

        fn take(&mut self, id: u32) {
            for shown in self.elements.values_mut() {
                shown.children.retain(|child| *child != id);
            }
        }

        fn drop(&mut self, id: u32) {
            let gone = self.elements.remove(&id).expect("an element of the page");
            gone.children.into_iter().for_each(|child| self.drop(child));
        }

        fn apply(&mut self, changes: &[Change]) {
            for change in changes.iter().cloned() {
                match change {
                    Change::Create { id, tag } => {
                        self.made += 1;
                        let new = Shown {
                            tag,
                            ..Shown::default()
                        };
                        assert!(self.elements.insert(id, new).is_none());
                    }
                    Change::Text { id, text } => {
                        assert!(self.at(id).children.is_empty(), "text over elements");
                        self.at(id).text = text;
                    }
                    Change::Attribute { id, name, value } => {
                        match value {
                            Some(value) => self.at(id).attributes.insert(name, value),
                            None => Some(self.at(id).attributes.remove(&name).expect("was set")),
                        };
                    }
                    Change::Place { id, parent, before } => {
                        self.placed += 1;
                        self.take(id);
                        assert!(self.at(parent).text.is_empty(), "elements over text");
                        let children = &mut self.at(parent).children;
                        let at = match before {
                            Some(b) => children.iter().position(|c| *c == b).expect("a sibling"),
                            None => children.len(),
                        };
                        children.insert(at, id);
                    }
                    Change::Remove { id } => {
                        self.take(id);
                        self.drop(id);
                    }
                    Change::Click { id, on } => {
                        assert_ne!(self.at(id).clicks, on);
                        self.at(id).clicks = on;
                    }
                    Change::Input { id, on } => {
                        assert_ne!(self.at(id).inputs, on);
                        self.at(id).inputs = on;
                    }
                }
            }
        }

        fn html(&self, id: u32) -> String {
            let shown = &self.elements[&id];
            let inside: String = shown.children.iter().map(|c| self.html(*c)).collect();
            format!(
                "<{} {:?} {} {}>{}{inside}</>",
                shown.tag, shown.attributes, shown.clicks, shown.inputs, shown.text
            )
        }
    }

    fn text(value: &str) -> Value {
        Value::string(value)
    }

    fn element(
        tag: &str,
        key: &str,
        value: &str,
        attributes: &[(&str, &str)],
        children: Vec<Value>,
        [click, typed]: [Option<Value>; 2],
    ) -> Value {
        let mut map = Map::default();
        for (name, value) in attributes {
            let _ = map.insert(text(name), text(value));
        }
        let fields = [
            ("tag", text(tag)),
            ("key", text(key)),
            ("text", text(value)),
            ("attributes", Value::Map(std::rc::Rc::new(map))),
            ("children", Value::array(children)),
            ("click", Value::Option(click.map(Box::new))),
            ("typed", Value::Option(typed.map(Box::new))),
        ];
        let fields = flux_value::Fields::from_pairs(fields.map(|(n, v)| (n.into(), v)));
        Value::user_struct("__mod_1__Element", fields)
    }

    fn rows(keys: &[&str]) -> Value {
        let row = |key: &&str| element("p", key, key, &[], vec![], [None, None]);
        element(
            "div",
            "",
            "",
            &[],
            keys.iter().map(row).collect(),
            [None, None],
        )
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.below(of.len() as u64) as usize]
        }

        fn element(&mut self, depth: u32) -> Value {
            let tag = self.pick(&["div", "p", "a"]);
            let key = self.pick(&["", "", "1", "2", "3", "4"]);
            let mut attributes = Vec::new();
            for name in ["class", "href"] {
                if self.below(2) == 0 {
                    attributes.push((name, self.pick(&["x", "y", "javascript:x"])));
                }
            }
            let actions =
                [3, 4].map(|n| (self.below(n) == 0).then(|| text(self.pick(&["A", "B"]))));
            let count = if depth == 0 { 0 } else { self.below(6) };
            let children: Vec<_> = (0..count).map(|_| self.element(depth - 1)).collect();
            let value = if children.is_empty() {
                self.pick(&["", "a", "b"])
            } else {
                ""
            };
            element(tag, key, value, &attributes, children, actions)
        }
    }

    /// Whatever the page was, the changes make it what drawing the new one
    /// from nothing gives.
    #[test]
    fn changes_give_the_page_drawn_from_nothing() {
        for seed in 1..400 {
            let mut random = Random(0x9E37_79B9_7F4A_7C15 ^ (seed << 20));
            let (mut dom, mut model) = (Dom::default(), Model::new());
            for _ in 0..8 {
                let page = random.element(3);
                let mut changes = Vec::new();
                dom.show(&page, &mut changes);
                model.apply(&changes);

                let (mut fresh, mut expected) = (Dom::default(), Model::new());
                let mut changes = Vec::new();
                fresh.show(&page, &mut changes);
                expected.apply(&changes);
                assert_eq!(model.html(0), expected.html(0), "seed {seed}");
                assert_eq!(model.elements.len(), expected.elements.len(), "seed {seed}");
                let clicks = model.elements.iter().filter(|(_, e)| e.clicks);
                let clicks: HashSet<u32> = clicks.map(|(id, _)| *id).collect();
                assert_eq!(clicks, dom.clicks.keys().copied().collect(), "seed {seed}");
                let inputs = model.elements.values().filter(|e| e.inputs).count();
                assert_eq!(inputs, dom.inputs.len(), "seed {seed}");

                let mut again = Vec::new();
                dom.show(&page, &mut again);
                assert_eq!(again, [], "nothing changed");
            }
        }
    }

    #[test]
    fn only_differences_change() {
        let (mut dom, mut model) = (Dom::default(), Model::new());
        let mut show = |page: &Value| {
            let mut changes = Vec::new();
            dom.show(page, &mut changes);
            (model.made, model.placed) = (0, 0);
            model.apply(&changes);
            (changes.len(), model.made, model.placed)
        };
        show(&rows(&["a", "b", "c", "d", "e"]));
        assert_eq!(show(&rows(&["b", "c", "d", "e"])), (1, 0, 0), "removed");
        assert_eq!(show(&rows(&["e", "b", "c", "d"])), (1, 0, 1), "moved");
        assert_eq!(show(&rows(&["e", "b", "x", "c", "d"])), (3, 1, 1), "added");
        assert_eq!(show(&text("no page")), (0, 0, 0));
    }

    #[test]
    fn a_forbidden_address_is_not_set() {
        let link = |url| element("a", "", "x", &[("href", url)], vec![], [None, None]);
        let mut dom = Dom::default();
        let mut show = |url| {
            let mut changes = Vec::new();
            dom.show(&link(url), &mut changes);
            to_json(&changes)
        };
        assert_eq!(
            show("javascript:x"),
            r#"[["new",1,"a"],["text",1,"x"],["put",1,0,0]]"#
        );
        assert_eq!(show("/\"\n"), r#"[["set",1,"href","/\"\u000a"]]"#);
        assert_eq!(show("data:text/html,x"), r#"[["unset",1,"href"]]"#);
        assert_eq!(show("vbscript:x"), "[]");
        assert_eq!(dom.warnings.len(), 3);
        assert!(dom.warnings[0].contains("`href` of `a`"));
    }
}
