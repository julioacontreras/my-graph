//! Compact containers for ids. Ids are given in sequence and never reused, so
//! position can replace hashing: no key is stored and no room is left empty
//! beyond the block that is being filled.
//!
//! Copies share every block that has not changed since, like [`CowMap`].

use std::sync::Arc;

use crate::cow_map::CowMap;

/// Ids per block of a [`Slots`]. A change to a block that a copy shares copies
/// all of it: larger ones make small writes slower.
const BLOCK: usize = 32;
/// Blocks per directory.
const FANOUT: usize = 128;

/// A map from ids to values, in blocks of consecutive ids. A block without
/// values takes one pointer: the graphs of a database share its ids.
#[derive(Debug, Clone)]
pub struct Slots<T> {
    dirs: Vec<Option<Arc<Directory<T>>>>,
    len: usize,
}

type Directory<T> = [Option<Arc<Block<T>>>; FANOUT];

#[derive(Debug, Clone)]
struct Block<T> {
    items: [Option<T>; BLOCK],
    used: usize,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Slots { dirs: Vec::new(), len: 0 }
    }
}

/// The directory, block and item of an id.
#[inline]
fn position(id: u64) -> (usize, usize, usize) {
    // an id too large for the platform is in no directory
    let id = usize::try_from(id).unwrap_or(usize::MAX);
    (id / BLOCK / FANOUT, id / BLOCK % FANOUT, id % BLOCK)
}

impl<T> Slots<T> {
    #[inline]
    pub fn get(&self, id: u64) -> Option<&T> {
        let (dir, block, i) = position(id);
        self.dirs.get(dir)?.as_ref()?[block].as_ref()?.items[i].as_ref()
    }

    pub fn contains(&self, id: u64) -> bool {
        self.get(id).is_some()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Every id, in ascending order. Faster than collecting [`Slots::iter`].
    pub fn ids(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.len);
        for (d, dir) in self.dirs.iter().enumerate() {
            for (b, block) in dir.iter().flat_map(|dir| dir.iter()).enumerate() {
                let Some(block) = block else { continue };
                let first = ((d * FANOUT + b) * BLOCK) as u64;
                if block.used == BLOCK {
                    out.extend(first..first + BLOCK as u64);
                } else {
                    let used = block.items.iter().enumerate().filter(|(_, item)| item.is_some());
                    out.extend(used.map(|(i, _)| first + i as u64));
                }
            }
        }
        out
    }

    /// Every id with its value, in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &T)> + '_ {
        let dirs = self.dirs.iter().enumerate().filter_map(|(d, dir)| Some((d, dir.as_ref()?)));
        let blocks = dirs.flat_map(|(d, dir)| dir.iter().enumerate().map(move |(b, block)| (d * FANOUT + b, block)));
        blocks.filter_map(|(b, block)| Some((b, block.as_ref()?))).flat_map(|(b, block)| {
            let items = block.items.iter().enumerate();
            items.filter_map(move |(i, item)| Some(((b * BLOCK + i) as u64, item.as_ref()?)))
        })
    }
}

impl<T: Clone> Slots<T> {
    /// The value of `id`, to change it. Copies its block if it is shared.
    #[inline]
    pub fn get_mut(&mut self, id: u64) -> Option<&mut T> {
        let (dir, block, i) = position(id);
        let dir = Arc::make_mut(self.dirs.get_mut(dir)?.as_mut()?);
        Arc::make_mut(dir[block].as_mut()?).items[i].as_mut()
    }

    /// Stores `value` and returns the previous one.
    pub fn insert(&mut self, id: u64, value: T) -> Option<T> {
        let (dir, block, i) = position(id);
        if dir >= self.dirs.len() {
            self.dirs.resize_with(dir + 1, || None);
        }
        let dir = Arc::make_mut(self.dirs[dir].get_or_insert_with(|| Arc::new([const { None }; FANOUT])));
        let new = || Arc::new(Block { used: 0, items: [const { None }; BLOCK] });
        let block = Arc::make_mut(dir[block].get_or_insert_with(new));
        let old = block.items[i].replace(value);
        if old.is_none() {
            block.used += 1;
            self.len += 1;
        }
        old
    }

    pub fn remove(&mut self, id: u64) -> Option<T> {
        if !self.contains(id) {
            return None; // nothing to copy
        }
        let (dir, block, i) = position(id);
        let dir = Arc::make_mut(self.dirs[dir].as_mut()?);
        let shared = dir[block].as_mut()?;
        let items = Arc::make_mut(shared);
        let old = items.items[i].take()?;
        items.used -= 1;
        if items.used == 0 {
            dir[block] = None;
        }
        self.len -= 1;
        Some(old)
    }
}

/// A sorted set of ids, 64 per word: consecutive ids take a few bits each.
#[derive(Debug, Clone, Default)]
pub struct IdBits {
    words: CowMap<u64, u64>,
    len: usize,
}

impl IdBits {
    /// Returns whether `id` is new.
    pub fn insert(&mut self, id: u64) -> bool {
        let word = self.words.get_or_default(id / 64);
        let bit = 1 << (id % 64);
        let new = *word & bit == 0;
        *word |= bit;
        self.len += usize::from(new);
        new
    }

    pub fn contains(&self, id: u64) -> bool {
        self.words.get(&(id / 64)).is_some_and(|word| word & (1 << (id % 64)) != 0)
    }

    /// Returns whether `id` was there.
    pub fn remove(&mut self, id: u64) -> bool {
        if !self.contains(id) {
            return false; // nothing to copy
        }
        let Some(word) = self.words.get_mut(&(id / 64)) else { return false };
        let bit = 1 << (id % 64);
        *word &= !bit;
        if *word == 0 {
            self.words.remove(&(id / 64));
        }
        self.len -= 1;
        true
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The ids in ascending order. Faster than collecting [`IdBits::iter`].
    pub fn to_vec(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.len);
        for (base, word) in self.words.iter() {
            let base = base * 64;
            if *word == u64::MAX {
                out.extend(base..base + 64);
                continue;
            }
            let mut left = *word;
            while left != 0 {
                out.push(base + u64::from(left.trailing_zeros()));
                left &= left - 1;
            }
        }
        out
    }

    /// The ids in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.words.iter().flat_map(|(base, word)| {
            let mut left = *word;
            std::iter::from_fn(move || {
                let bit = (left != 0).then(|| left.trailing_zeros())?;
                left &= left - 1;
                Some(base * 64 + u64::from(bit))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn same(slots: &Slots<u64>, bits: &IdBits, model: &BTreeMap<u64, u64>) {
        assert!(slots.iter().map(|(id, v)| (id, *v)).eq(model.iter().map(|(id, v)| (*id, *v))));
        assert!(slots.ids().iter().eq(model.keys()));
        assert!(bits.iter().eq(model.keys().copied()));
        assert!(bits.to_vec().iter().eq(model.keys()));
    }

    /// Random changes on both containers and on a `BTreeMap` give the same, and
    /// copies made on the way keep what they had.
    #[test]
    fn behave_like_a_sorted_map() {
        let (mut slots, mut bits, mut model) = (Slots::default(), IdBits::default(), BTreeMap::new());
        let mut copies = Vec::new();
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        for step in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // some ids are close together and some far apart
            let id = if x & 1 == 0 { (x >> 8) % 300 } else { (x >> 8) % 300 * 1_000 };
            if (x >> 40) % 5 < if step < 10_000 { 3 } else { 2 } {
                assert_eq!(bits.insert(id), !model.contains_key(&id));
                assert_eq!(slots.insert(id, step), model.insert(id, step));
            } else {
                assert_eq!(bits.remove(id), model.contains_key(&id));
                assert_eq!(slots.remove(id), model.remove(&id));
            }
            assert_eq!((slots.len(), bits.len()), (model.len(), model.len()));
            assert_eq!(slots.get(id), model.get(&id));
            if step % 500 == 0 {
                same(&slots, &bits, &model);
                copies.push((slots.clone(), bits.clone(), model.clone()));
            }
        }
        for id in model.into_keys() {
            slots.get_mut(id).expect("in the model");
            slots.remove(id);
            bits.remove(id);
        }
        assert!(slots.is_empty() && bits.is_empty() && bits.words.is_empty());
        let mut blocks = slots.dirs.iter().flatten().flat_map(|dir| dir.iter());
        assert!(blocks.all(Option::is_none), "empty blocks are freed");
        copies.iter().for_each(|(slots, bits, model)| same(slots, bits, model));
        assert_eq!(slots.get(u64::MAX), None);
        assert_eq!(slots.remove(u64::MAX), None);
    }
}
