//! Compact containers for ids. Ids are given in sequence and never reused, so
//! position can replace hashing: no key is stored and no room is left empty
//! beyond the block that is being filled.

use std::collections::BTreeMap;

/// Ids per block of a [`Slots`].
const BLOCK: usize = 64;

/// A map from ids to values, in blocks of consecutive ids. A block without
/// values takes one pointer: the graphs of a database share its ids.
#[derive(Debug, Clone)]
pub struct Slots<T> {
    blocks: Vec<Option<Box<Block<T>>>>,
    len: usize,
}

#[derive(Debug, Clone)]
struct Block<T> {
    used: usize,
    items: [Option<T>; BLOCK],
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Slots { blocks: Vec::new(), len: 0 }
    }
}

fn position(id: u64) -> (usize, usize) {
    // an id too large for the platform is in no block
    let id = usize::try_from(id).unwrap_or(usize::MAX);
    (id / BLOCK, id % BLOCK)
}

impl<T> Slots<T> {
    #[inline]
    pub fn get(&self, id: u64) -> Option<&T> {
        let (block, i) = position(id);
        self.blocks.get(block)?.as_ref()?.items[i].as_ref()
    }

    #[inline]
    pub fn get_mut(&mut self, id: u64) -> Option<&mut T> {
        let (block, i) = position(id);
        self.blocks.get_mut(block)?.as_mut()?.items[i].as_mut()
    }

    pub fn contains(&self, id: u64) -> bool {
        self.get(id).is_some()
    }

    /// Stores `value` and returns the previous one.
    pub fn insert(&mut self, id: u64, value: T) -> Option<T> {
        let (block, i) = position(id);
        if block >= self.blocks.len() {
            self.blocks.resize_with(block + 1, || None);
        }
        let block =
            self.blocks[block].get_or_insert_with(|| Box::new(Block { used: 0, items: [const { None }; BLOCK] }));
        let old = block.items[i].replace(value);
        if old.is_none() {
            block.used += 1;
            self.len += 1;
        }
        old
    }

    pub fn remove(&mut self, id: u64) -> Option<T> {
        let (index, i) = position(id);
        let slot = self.blocks.get_mut(index)?;
        let block = slot.as_mut()?;
        let old = block.items[i].take()?;
        self.len -= 1;
        block.used -= 1;
        if block.used == 0 {
            *slot = None;
        }
        Some(old)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Every id with its value, in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &T)> + '_ {
        self.blocks.iter().enumerate().filter_map(|(b, block)| Some((b, block.as_ref()?))).flat_map(|(b, block)| {
            let items = block.items.iter().enumerate();
            items.filter_map(move |(i, item)| Some(((b * BLOCK + i) as u64, item.as_ref()?)))
        })
    }
}

/// A sorted set of ids, 64 per word: consecutive ids take a few bits each.
#[derive(Debug, Clone, Default)]
pub struct IdBits {
    words: BTreeMap<u64, u64>,
    len: usize,
}

impl IdBits {
    /// Returns whether `id` is new.
    pub fn insert(&mut self, id: u64) -> bool {
        let word = self.words.entry(id / 64).or_default();
        let bit = 1 << (id % 64);
        let new = *word & bit == 0;
        *word |= bit;
        self.len += usize::from(new);
        new
    }

    /// Returns whether `id` was there.
    pub fn remove(&mut self, id: u64) -> bool {
        let Some(word) = self.words.get_mut(&(id / 64)) else { return false };
        let bit = 1 << (id % 64);
        let found = *word & bit != 0;
        *word &= !bit;
        if *word == 0 {
            self.words.remove(&(id / 64));
        }
        self.len -= usize::from(found);
        found
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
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
    use super::*;

    /// Random changes on both containers and on a `BTreeMap` give the same.
    #[test]
    fn behave_like_a_sorted_map() {
        let (mut slots, mut bits, mut model) = (Slots::default(), IdBits::default(), BTreeMap::new());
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
                assert!(slots.iter().map(|(id, v)| (id, *v)).eq(model.iter().map(|(id, v)| (*id, *v))));
                assert!(bits.iter().eq(model.keys().copied()));
            }
        }
        for id in model.into_keys() {
            slots.get_mut(id).expect("in the model");
            slots.remove(id);
            bits.remove(id);
        }
        assert!(slots.is_empty() && bits.is_empty() && bits.words.is_empty());
        assert!(slots.blocks.iter().all(Option::is_none), "empty blocks are freed");
        assert_eq!(slots.get(u64::MAX), None);
        assert_eq!(slots.remove(u64::MAX), None);
    }
}
