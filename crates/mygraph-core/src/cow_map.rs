//! A sorted map whose copies share everything that has not changed.
//!
//! Copying it takes constant time. A change to a map that shares its blocks
//! copies those on the way to the entry, a few hundred bytes each; without
//! copies it is made in place.

use std::mem;
use std::sync::Arc;

/// Entries per block.
const MAX: usize = 32;

/// A B+ tree: all the entries are in the leaves, all at the same depth.
#[derive(Debug, Clone)]
pub struct CowMap<K, V> {
    root: Option<Arc<Block<K, V>>>,
    len: usize,
}

#[derive(Debug, Clone)]
enum Block<K, V> {
    Leaf(Vec<(K, V)>),
    /// Each child with a key that is not above any of its own, and is above
    /// all those of the child before.
    Inner(Vec<Child<K, V>>),
}

impl<K, V> Default for CowMap<K, V> {
    fn default() -> Self {
        CowMap { root: None, len: 0 }
    }
}

/// The child that has `key`, if any has it.
fn child_of<K: Ord, V>(children: &[Child<K, V>], key: &K) -> usize {
    children.partition_point(|(first, _)| first <= key).saturating_sub(1)
}

/// Inserts at `i`. A full block is split and its second half returned; adding
/// at the end leaves it full, so entries that arrive in order waste no room.
fn insert_at<T>(items: &mut Vec<T>, i: usize, item: T) -> Option<Vec<T>> {
    if items.len() < MAX {
        items.insert(i, item);
        return None;
    }
    if i == MAX {
        return Some(vec![item]);
    }
    let mut right = items.split_off(MAX / 2);
    match i.checked_sub(MAX / 2) {
        Some(i) => right.insert(i, item),
        None => items.insert(i, item),
    }
    Some(right)
}

type Split<K, V> = Option<Child<K, V>>;

impl<K: Ord + Clone, V: Clone> Block<K, V> {
    fn insert(&mut self, key: K, value: V) -> (Option<V>, Split<K, V>) {
        match self {
            Block::Leaf(entries) => match entries.binary_search_by(|(k, _)| k.cmp(&key)) {
                Ok(i) => (Some(mem::replace(&mut entries[i].1, value)), None),
                Err(i) => {
                    let right = insert_at(entries, i, (key, value));
                    (None, right.map(|r| (r[0].0.clone(), Arc::new(Block::Leaf(r)))))
                }
            },
            Block::Inner(children) => {
                let i = child_of(children, &key);
                if key < children[i].0 {
                    children[i].0 = key.clone();
                }
                let (old, split) = Arc::make_mut(&mut children[i].1).insert(key, value);
                let right = split.and_then(|new| insert_at(children, i + 1, new));
                (old, right.map(|r| (r[0].0.clone(), Arc::new(Block::Inner(r)))))
            }
        }
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        match self {
            Block::Leaf(entries) => {
                let i = entries.binary_search_by(|(k, _)| k.cmp(key)).ok()?;
                Some(entries.remove(i).1)
            }
            Block::Inner(children) => {
                let i = child_of(children, key);
                let child = Arc::make_mut(&mut children[i].1);
                let old = child.remove(key)?;
                let len = child.len();
                if len == 0 {
                    children.remove(i);
                } else if len < MAX / 4 {
                    // join it with a neighbour if both fit with room to spare
                    let left = i.saturating_sub(1);
                    if left + 1 < children.len() && children[left].1.len() + children[left + 1].1.len() <= MAX / 2 {
                        let right = Arc::unwrap_or_clone(children.remove(left + 1).1);
                        Arc::make_mut(&mut children[left].1).append(right);
                    }
                }
                Some(old)
            }
        }
    }

    fn append(&mut self, other: Self) {
        match (self, other) {
            (Block::Leaf(a), Block::Leaf(b)) => a.extend(b),
            (Block::Inner(a), Block::Inner(b)) => a.extend(b),
            _ => unreachable!("neighbours are at the same depth"),
        }
    }
}

impl<K, V> Block<K, V> {
    fn len(&self) -> usize {
        match self {
            Block::Leaf(entries) => entries.len(),
            Block::Inner(children) => children.len(),
        }
    }
}

impl<K: Ord + Clone, V: Clone> CowMap<K, V> {
    pub fn get(&self, key: &K) -> Option<&V> {
        let mut block = &**self.root.as_ref()?;
        loop {
            match block {
                Block::Leaf(entries) => {
                    let i = entries.binary_search_by(|(k, _)| k.cmp(key)).ok()?;
                    return Some(&entries[i].1);
                }
                Block::Inner(children) => block = &children[child_of(children, key)].1,
            }
        }
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    /// The value of `key`, to change it. Copies the shared blocks on the way.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let mut block = Arc::make_mut(self.root.as_mut()?);
        loop {
            match block {
                Block::Leaf(entries) => {
                    let i = entries.binary_search_by(|(k, _)| k.cmp(key)).ok()?;
                    return Some(&mut entries[i].1);
                }
                Block::Inner(children) => {
                    let i = child_of(children, key);
                    block = Arc::make_mut(&mut children[i].1);
                }
            }
        }
    }

    /// The value of `key`, added first if it is missing.
    pub fn get_or_default(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        if !self.contains_key(&key) {
            self.insert(key.clone(), V::default());
        }
        self.get_mut(&key).expect("just added")
    }

    /// Stores `value` and returns the previous one.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let Some(root) = &mut self.root else {
            self.root = Some(Arc::new(Block::Leaf(vec![(key, value)])));
            self.len = 1;
            return None;
        };
        let (old, split) = Arc::make_mut(root).insert(key, value);
        if let Some(right) = split {
            let first = match &**root {
                Block::Leaf(entries) => entries[0].0.clone(),
                Block::Inner(children) => children[0].0.clone(),
            };
            *root = Arc::new(Block::Inner(vec![(first, Arc::clone(root)), right]));
        }
        self.len += usize::from(old.is_none());
        old
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        if !self.contains_key(key) {
            return None; // nothing to copy
        }
        let root = self.root.as_mut()?;
        let old = Arc::make_mut(root).remove(key);
        self.len -= usize::from(old.is_some());
        while let Block::Inner(children) = &**root {
            let [(_, only)] = &children[..] else { break };
            *root = Arc::clone(only);
        }
        if self.len == 0 {
            self.root = None;
        }
        old
    }
}

impl<K, V> CowMap<K, V> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Every entry, in key order.
    pub fn iter(&self) -> Iter<'_, K, V> {
        let mut iter = Iter::default();
        if let Some(root) = &self.root {
            iter.descend(root, |_| 0, |_| 0);
        }
        iter
    }

    /// The entries from `low` on, in key order.
    pub fn iter_from(&self, low: &K) -> Iter<'_, K, V>
    where
        K: Ord,
    {
        let mut iter = Iter::default();
        if let Some(root) = &self.root {
            iter.descend(root, |children| child_of(children, low), |entries| entries.partition_point(|(k, _)| k < low));
        }
        iter
    }
}

type Child<K, V> = (K, Arc<Block<K, V>>);

/// Entries of a [`CowMap`] in key order.
pub struct Iter<'a, K, V> {
    leaf: std::slice::Iter<'a, (K, V)>,
    /// What is left of each block above the leaf.
    above: Vec<std::slice::Iter<'a, Child<K, V>>>,
}

impl<K, V> Default for Iter<'_, K, V> {
    fn default() -> Self {
        Iter { leaf: [].iter(), above: Vec::new() }
    }
}

impl<'a, K, V> Iter<'a, K, V> {
    fn descend(
        &mut self,
        mut block: &'a Block<K, V>,
        child: impl Fn(&[Child<K, V>]) -> usize,
        entry: impl Fn(&[(K, V)]) -> usize,
    ) {
        while let Block::Inner(children) = block {
            let i = child(children);
            self.above.push(children[i + 1..].iter());
            block = &children[i].1;
        }
        if let Block::Leaf(entries) = block {
            self.leaf = entries[entry(entries)..].iter();
        }
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((k, v)) = self.leaf.next() {
                return Some((k, v));
            }
            match self.above.last_mut()?.next() {
                Some((_, block)) => self.descend(block, |_| 0, |_| 0),
                None => {
                    self.above.pop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn same(map: &CowMap<u64, u64>, model: &BTreeMap<u64, u64>) {
        assert_eq!(map.len(), model.len());
        assert!(map.iter().eq(model.iter()));
    }

    /// Random changes give the same as a `BTreeMap`, and copies made on the
    /// way keep what they had.
    #[test]
    fn behaves_like_a_sorted_map_and_copies_do_not_change() {
        let (mut map, mut model) = (CowMap::default(), BTreeMap::new());
        let mut copies = Vec::new();
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        for step in 0..60_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let key = (x >> 8) % 5_000;
            let growing = step % 30_000 < 18_000;
            match (x >> 40) % 10 {
                9 => {
                    if let Some(v) = map.get_mut(&key) {
                        *v += 1;
                        *model.get_mut(&key).unwrap() += 1;
                    }
                }
                n if n < if growing { 6 } else { 1 } => assert_eq!(map.insert(key, step), model.insert(key, step)),
                _ => assert_eq!(map.remove(&key), model.remove(&key)),
            }
            assert_eq!(map.get(&key), model.get(&key));
            if step % 3_000 == 0 {
                same(&map, &model);
                assert!(map.iter_from(&key).eq(model.range(key..)));
                copies.push((map.clone(), model.clone()));
            }
        }
        copies.iter().for_each(|(map, model)| same(map, model));
        for key in model.into_keys() {
            assert!(map.remove(&key).is_some());
        }
        assert!(map.is_empty() && map.root.is_none() && map.iter().next().is_none());
        assert_eq!(*map.get_or_default(3), 0);
    }

    #[test]
    fn entries_in_order_fill_the_blocks() {
        let mut map = CowMap::default();
        (0..MAX as u64 * MAX as u64).for_each(|i| assert_eq!(map.insert(i, i), None));
        let Some(Block::Inner(children)) = map.root.as_deref() else { panic!("two levels") };
        assert!(children.iter().all(|(_, c)| c.len() == MAX));
    }
}
