//! Compact property storage for stored nodes and relationships.
//!
//! A `BTreeMap<String, Value>` allocates a whole tree leaf (room for 11
//! entries, ~650 bytes) even for one property, and each node owns a copy of
//! every key. [`Properties`] keeps only the values, in the order of their keys
//! (so iteration order matches `PropertyMap`). The list of keys is shared, through
//! a [`KeyInterner`], by every node and relationship that has the same ones.
//! Without properties it takes one pointer.

use std::collections::HashSet;
use std::sync::Arc;

use crate::value::{PropertyMap, Value};

/// The keys of an element, sorted.
type Keys = Arc<[Arc<str>]>;

/// Shares one allocation per distinct property key and list of keys.
/// Copies share it until one of them adds a key or a list.
#[derive(Debug, Clone, Default)]
pub struct KeyInterner(Arc<Interned>);

#[derive(Debug, Clone, Default)]
struct Interned {
    keys: HashSet<Arc<str>>,
    lists: HashSet<Keys>,
    /// How many lists there may be before those no longer used are dropped.
    max_lists: usize,
}

impl KeyInterner {
    pub fn intern(&mut self, key: &str) -> Arc<str> {
        if let Some(k) = self.0.keys.get(key) {
            return Arc::clone(k);
        }
        let k: Arc<str> = Arc::from(key);
        Arc::make_mut(&mut self.0).keys.insert(Arc::clone(&k));
        k
    }

    fn list(&mut self, keys: Vec<Arc<str>>) -> Keys {
        if let Some(list) = self.0.lists.get(&keys[..]) {
            return Arc::clone(list);
        }
        let interned = Arc::make_mut(&mut self.0);
        if interned.lists.len() >= interned.max_lists.max(64) {
            interned.lists.retain(|list| Arc::strong_count(list) > 1);
            interned.max_lists = interned.lists.len() * 2;
        }
        let list: Keys = keys.into();
        interned.lists.insert(Arc::clone(&list));
        list
    }

    /// Every key interned so far, in no particular order.
    pub fn names(&self) -> impl Iterator<Item = &str> + '_ {
        self.0.keys.iter().map(|k| &**k)
    }
}

/// The properties of a stored node or relationship, sorted by key. Copies share
/// them until one of them changes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Properties(Option<Arc<Entries>>);

/// At least one, with a value for each key.
#[derive(Debug, Clone, PartialEq)]
struct Entries {
    keys: Keys,
    values: Box<[Value]>,
}

impl Properties {
    /// Builds from a map whose `null` values were already dropped.
    pub fn from_map(map: PropertyMap, keys: &mut KeyInterner) -> Self {
        // BTreeMap iterates in key order, so both lists come out sorted
        let (names, values) = map.into_iter().map(|(k, v)| (keys.intern(&k), v)).unzip();
        Self::new(names, values, keys)
    }

    fn new(names: Vec<Arc<str>>, values: Vec<Value>, keys: &mut KeyInterner) -> Self {
        Properties((!names.is_empty()).then(|| Arc::new(Entries { keys: keys.list(names), values: values.into() })))
    }

    fn take(&mut self) -> (Vec<Arc<str>>, Vec<Value>) {
        let taken = self.0.take().map(Arc::unwrap_or_clone);
        taken.map(|e| (e.keys.to_vec(), e.values.into_vec())).unwrap_or_default()
    }

    fn find(&self, key: &str) -> Result<usize, usize> {
        self.0.as_ref().map_or(Err(0), |e| e.keys.binary_search_by(|k| (**k).cmp(key)))
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        let e = self.0.as_ref()?;
        let i = e.keys.binary_search_by(|k| (**k).cmp(key)).ok()?;
        Some(&e.values[i])
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.find(key).is_ok()
    }

    pub fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |e| e.values.len())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Entries in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> + '_ {
        self.0.iter().flat_map(|e| e.keys.iter().map(|k| &**k).zip(e.values.iter()))
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.iter().map(|(k, _)| k)
    }

    pub fn to_map(&self) -> PropertyMap {
        self.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    pub fn into_map(mut self) -> PropertyMap {
        let (names, values) = self.take();
        names.iter().map(|k| k.to_string()).zip(values).collect()
    }

    /// Sets `key` and returns the previous value.
    pub fn insert(&mut self, key: &str, value: Value, keys: &mut KeyInterner) -> Option<Value> {
        match (self.find(key), &mut self.0) {
            (Ok(i), Some(e)) => Some(std::mem::replace(&mut Arc::make_mut(e).values[i], value)),
            (Ok(i) | Err(i), _) => {
                let (mut names, mut values) = self.take();
                names.insert(i, keys.intern(key));
                values.insert(i, value);
                *self = Self::new(names, values, keys);
                None
            }
        }
    }

    /// Removes `key` and returns its value.
    pub fn remove(&mut self, key: &str, keys: &mut KeyInterner) -> Option<Value> {
        let i = self.find(key).ok()?;
        let (mut names, mut values) = self.take();
        names.remove(i);
        let old = values.remove(i);
        *self = Self::new(names, values, keys);
        Some(old)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_insert_remove_and_shared_keys() {
        let mut keys = KeyInterner::default();
        let map = PropertyMap::from([("b".into(), Value::from(2)), ("a".into(), Value::from(1))]);
        let mut p = Properties::from_map(map.clone(), &mut keys);
        assert_eq!(p.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(p.get("b"), Some(&Value::from(2)));
        assert_eq!(p.get("c"), None);

        assert_eq!(p.insert("c", Value::from(3), &mut keys), None);
        assert_eq!(p.insert("a", Value::from(10), &mut keys), Some(Value::from(1)));
        assert_eq!(p.keys().collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(p.remove("b", &mut keys), Some(Value::from(2)));
        assert_eq!(p.remove("b", &mut keys), None);
        assert_eq!(p.to_map(), PropertyMap::from([("a".into(), Value::from(10)), ("c".into(), Value::from(3))]));

        let q = Properties::from_map(map.clone(), &mut keys);
        let r = Properties::from_map(map, &mut keys);
        let list = |p: &Properties| Arc::clone(&p.0.as_ref().unwrap().keys);
        assert!(Arc::ptr_eq(&list(&q), &list(&r)), "the list of keys is shared");
        assert!(Arc::ptr_eq(&list(&p)[0], &list(&q)[0]), "and each key");
        assert_eq!(p.remove("a", &mut keys), Some(Value::from(10)));
        assert_eq!(p.remove("c", &mut keys), Some(Value::from(3)));
        assert!(p.is_empty() && p == Properties::default() && p.to_map().is_empty());
        assert_eq!(std::mem::size_of::<Properties>(), 8);
    }

    #[test]
    fn lists_of_keys_that_nobody_uses_are_dropped() {
        let mut keys = KeyInterner::default();
        for i in 0..10_000 {
            Properties::from_map(PropertyMap::from([(format!("k{}", i % 200), Value::from(i))]), &mut keys);
        }
        assert!(keys.0.lists.len() <= 65, "{}", keys.0.lists.len());
    }
}
