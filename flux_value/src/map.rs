//! What a `Map` value holds: found by hash, gone over in key order.

use std::cmp::Ordering;
use std::hash::Hasher;
use std::sync::OnceLock;

use hashbrown::HashTable;

use crate::{int_to_i128, ArithError, Value, MAX_COLLECTION_LEN};

/// Keys are integers (any width, by value), `String`, `Bool`, or `Char`. Each
/// entry keeps the key's own value, with its integer width.
///
/// Entries stay where they were added. Their order by key is found when a
/// program first asks for it, and kept until a new key comes. So that neither
/// a write between two loops nor keys that come in order cost a sort, only
/// the keys added since the last time are sorted, and merged into the rest.
#[derive(Clone, Default)]
pub struct Map {
    /// `None` where an entry was removed.
    entries: Vec<Option<(Value, Value)>>,
    /// Per entry: its hash, and its place in `entries`.
    index: HashTable<(u32, u32)>,
    /// Places in `entries`; those of removed ones may still be here. The
    /// first `sorted` are in key order, the rest as they were added.
    order: Vec<u32>,
    sorted: usize,
    /// All of `order` in key order, made when asked for.
    by_key: OnceLock<Vec<u32>>,
}

/// The hash of a key, or `None` for a value that cannot be one. The seed
/// differs from run to run, so that keys that collide cannot be prepared in
/// advance; nothing a program can see depends on it.
#[inline]
fn hash(key: &Value) -> Option<u32> {
    let seed = foldhash::SharedSeed::global_random();
    let mut hasher = foldhash::fast::FoldHasher::with_seed(0, seed);
    match key {
        Value::String(s) => hasher.write(s.as_bytes()),
        Value::Int { width, bits } => hasher.write_u64(int_to_i128(*width, *bits) as u64),
        Value::Bool(b) => hasher.write_u64(u64::from(*b)),
        Value::Char(c) => hasher.write_u64(u64::from(*c)),
        _ => return None,
    }
    Some(hasher.finish() as u32)
}

/// The table takes some bits from the top of a hash and some from the bottom.
#[inline]
fn spread(hash: u32) -> u64 {
    u64::from(hash) << 32 | u64::from(hash)
}

/// Orders keys: integers by value, strings by code point.
#[inline]
fn compare(a: &Value, b: &Value) -> Ordering {
    let kind = |v: &Value| match v {
        Value::Bool(_) => 0,
        Value::Int { .. } => 1,
        Value::Char(_) => 2,
        _ => 3,
    };
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.as_bytes().cmp(b.as_bytes()),
        (
            Value::Int { width, bits },
            Value::Int {
                width: other,
                bits: more,
            },
        ) => int_to_i128(*width, *bits).cmp(&int_to_i128(*other, *more)),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Char(a), Value::Char(b)) => a.cmp(b),
        _ => kind(a).cmp(&kind(b)),
    }
}

#[inline]
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.as_bytes() == b.as_bytes(),
        _ => compare(a, b) == Ordering::Equal,
    }
}

impl Map {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `v` can be a key.
    pub fn is_key(v: &Value) -> bool {
        matches!(
            v,
            Value::String(_) | Value::Int { .. } | Value::Bool(_) | Value::Char(_)
        )
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    #[inline]
    fn find(&self, hash: u32, key: &Value) -> Option<usize> {
        let found = self.index.find(spread(hash), |&(h, at)| {
            h == hash && self.key(at).is_some_and(|k| same(k, key))
        });
        found.map(|&(_, at)| at as usize)
    }

    #[inline]
    fn key(&self, at: u32) -> Option<&Value> {
        self.entries[at as usize].as_ref().map(|(key, _)| key)
    }

    #[inline]
    pub fn get(&self, key: &Value) -> Option<&Value> {
        let at = self.find(hash(key)?, key)?;
        self.entries[at].as_ref().map(|(_, value)| value)
    }

    pub fn get_mut(&mut self, key: &Value) -> Option<&mut Value> {
        let at = self.find(hash(key)?, key)?;
        self.entries[at].as_mut().map(|(_, value)| value)
    }

    pub fn contains_key(&self, key: &Value) -> bool {
        hash(key).is_some_and(|hash| self.find(hash, key).is_some())
    }

    /// Adds an entry or replaces the one of an equal key, with its key. Fails
    /// if there are too many, or for a value that cannot be a key.
    pub fn insert(&mut self, key: Value, value: Value) -> Result<(), ArithError> {
        let hash = hash(&key).ok_or(ArithError::KeyNotFound)?;
        if let Some(at) = self.find(hash, &key) {
            self.entries[at] = Some((key, value));
            return Ok(());
        }
        if self.len() as u64 >= MAX_COLLECTION_LEN {
            return Err(ArithError::AllocationLimit);
        }
        if let Some(order) = self.by_key.take() {
            self.sorted = order.len();
            self.order = order;
        }
        if self.sorted == self.order.len() {
            // The last one tells whether the new one belongs after it.
            while self.order.last().is_some_and(|at| self.key(*at).is_none()) {
                self.order.pop();
            }
            let last = self.order.last().and_then(|at| self.key(*at));
            let after = last.is_none_or(|last| compare(last, &key).is_lt());
            self.sorted = self.order.len() + usize::from(after);
        }
        // At most twice `MAX_COLLECTION_LEN`: see `remove`.
        let at = self.entries.len() as u32;
        self.order.push(at);
        self.entries.push(Some((key, value)));
        self.index
            .insert_unique(spread(hash), (hash, at), |&(hash, _)| spread(hash));
        Ok(())
    }

    /// Removes the entry of `key`, if there is one, and gives its value.
    pub fn remove(&mut self, key: &Value) -> Option<Value> {
        let hash = hash(key)?;
        let at = self.find(hash, key)?;
        let entry = self
            .index
            .find_entry(spread(hash), |&(_, other)| other as usize == at);
        entry.ok()?.remove();
        let (_, value) = self.entries[at].take()?;
        // Never more removed places than entries, but for a few.
        if self.entries.len() > 2 * self.len() + 16 {
            self.tighten();
        }
        Some(value)
    }

    /// Closes the gaps that removed entries left.
    fn tighten(&mut self) {
        let live = |at: &u32| self.entries[*at as usize].is_some();
        self.order = self.places().iter().copied().filter(live).collect();
        self.sorted = self.order.len();
        self.by_key.take();
        let mut next = 0;
        let moved: Vec<u32> = (self.entries.iter())
            .map(|entry| {
                let at = next;
                next += u32::from(entry.is_some());
                at
            })
            .collect();
        self.entries.retain(Option::is_some);
        let places = self.index.iter_mut().map(|(_, at)| at);
        for at in places.chain(&mut self.order) {
            *at = moved[*at as usize];
        }
    }

    /// The places of the entries in key order; some may be removed ones.
    fn places(&self) -> &[u32] {
        if self.sorted == self.order.len() {
            return &self.order;
        }
        self.by_key.get_or_init(|| self.merged())
    }

    fn merged(&self) -> Vec<u32> {
        let live = |at: &u32| self.entries[*at as usize].is_some();
        let by_key = |a: &u32, b: &u32| match (self.key(*a), self.key(*b)) {
            (Some(a), Some(b)) => compare(a, b),
            (a, b) => a.is_some().cmp(&b.is_some()),
        };
        // A few are sorted at once, without room for two parts.
        let sorted = if self.order.len() <= 16 {
            0
        } else {
            self.sorted
        };
        let (old, new) = self.order.split_at(sorted);
        let mut new: Vec<u32> = new.iter().copied().filter(live).collect();
        new.sort_unstable_by(by_key);
        if old.is_empty() {
            return new;
        }
        let old: Vec<u32> = old.iter().copied().filter(live).collect();
        let mut out = Vec::with_capacity(old.len() + new.len());
        let mut rest = &old[..];
        for at in new {
            let before = rest.partition_point(|other| by_key(other, &at).is_lt());
            out.extend_from_slice(&rest[..before]);
            out.push(at);
            rest = &rest[before..];
        }
        out.extend_from_slice(rest);
        out
    }

    /// The values, to change, in no particular order.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Value> {
        self.entries.iter_mut().flatten().map(|(_, value)| value)
    }

    /// The entries in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&Value, &Value)> {
        let entry = |at: &u32| self.entries[*at as usize].as_ref();
        self.places().iter().filter_map(entry).map(|(k, v)| (k, v))
    }
}

impl PartialEq for Map {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl std::fmt::Debug for Map {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{int_from_i128, IntWidth};
    use std::collections::BTreeMap;

    fn number(n: i64) -> Value {
        Value::int_i64(n)
    }

    /// The same random changes to a `Map` and to an ordered map, with looks
    /// at the order at random times.
    #[test]
    fn agrees_with_an_ordered_map() {
        let mut state = 7u64;
        let mut random = |n: u64| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) % n
        };
        for round in 0..300 {
            let keys = [3, 40, 1000][round % 3];
            let text = round % 2 == 0;
            let key = |n: i64| match text {
                true => Value::string(format!("k{n}")),
                false => number(n - 20),
            };
            let look = [2, 9, 60][round % 5 % 3];
            let (mut map, mut model) = (Map::new(), BTreeMap::new());
            let mut shared = None;
            for step in 0..400 {
                let n = random(keys) as i64;
                let order = match text {
                    true => (format!("k{n}"), 0),
                    false => (String::new(), n),
                };
                match random(10) {
                    0..=5 => {
                        map.insert(key(n), number(step)).unwrap();
                        model.insert(order, (key(n), number(step)));
                    }
                    6..=7 => {
                        let gone = model.remove(&order).map(|(_, v)| v);
                        assert_eq!(map.remove(&key(n)), gone);
                    }
                    8 => {
                        let there = model.get(&order).map(|(_, v)| v);
                        assert_eq!(map.get(&key(n)), there);
                        assert_eq!(map.contains_key(&key(n)), there.is_some());
                    }
                    _ => {
                        if let Some(v) = map.get_mut(&key(n)) {
                            *v = number(-step);
                            model.get_mut(&order).unwrap().1 = number(-step);
                        }
                    }
                }
                assert_eq!(map.len(), model.len());
                assert!(map.entries.len() <= 2 * map.len() + 17);
                if random(look) == 0 {
                    let entries = map.iter().map(|(k, v)| (k.clone(), v.clone()));
                    let want: Vec<_> = model.values().cloned().collect();
                    assert_eq!(entries.collect::<Vec<_>>(), want);
                }
                if step == 200 {
                    shared = Some((map.clone(), model.clone()));
                }
            }
            let (copy, model) = shared.unwrap();
            let values: Vec<_> = copy.iter().map(|(_, v)| v.clone()).collect();
            let want: Vec<_> = model.values().map(|(_, v)| v.clone()).collect();
            assert_eq!(values, want, "a copy does not change");
        }
    }

    #[test]
    fn integers_of_any_width_are_keys_by_value() {
        let small = int_from_i128(IntWidth::U8, 5).unwrap();
        let huge = int_from_i128(IntWidth::U64, u64::MAX as i128).unwrap();
        let mut map = Map::new();
        for (key, value) in [(huge.clone(), 1), (number(5), 2), (number(-1), 3)] {
            map.insert(key, number(value)).unwrap();
        }
        assert_eq!(map.get(&small), Some(&number(2)));
        // -1 and the largest `UInt64` have the same bits.
        assert_eq!(map.get(&number(-1)), Some(&number(3)));
        assert_eq!(map.get(&huge), Some(&number(1)));
        map.insert(small.clone(), number(4)).unwrap();
        let keys: Vec<_> = map.iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(keys, [number(-1), small, huge]);
    }

    #[test]
    fn equal_maps_need_not_be_built_alike() {
        let (mut a, mut b) = (Map::new(), Map::new());
        for n in 0..50 {
            a.insert(number(n), number(n)).unwrap();
            b.insert(number(49 - n), number(49 - n)).unwrap();
        }
        assert_eq!(a, b);
        a.remove(&number(3));
        assert_ne!(a, b);
        b.remove(&number(3));
        assert_eq!(a, b);
        assert!(Map::new().insert(Value::Unit, Value::Unit).is_err());
        assert!(a.get(&Value::Unit).is_none());
    }
}
