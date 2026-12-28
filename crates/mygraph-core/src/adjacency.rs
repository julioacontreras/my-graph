//! The relationships of a node, in a form that copies of the graph can share.

use std::sync::Arc;

use crate::graph::{Adjacent, RelId};

/// Relationships in one block at most: adding one copies the block.
const FEW: usize = 128;
/// Relationships per block of a longer list.
const CHUNK: usize = 512;

/// A list in creation order. Most nodes have one relationship or a few.
#[derive(Debug, Clone, Default)]
pub(crate) enum AdjacencyList {
    #[default]
    Empty,
    One(Adjacent),
    Few(Arc<[Adjacent]>),
    Many(Arc<Chunks>),
}

/// Changing a list copies one block, however many relationships it has.
#[derive(Debug, Clone, Default)]
pub(crate) struct Chunks {
    len: usize,
    /// None of them is empty.
    chunks: Vec<Arc<Vec<Adjacent>>>,
}

impl Chunks {
    fn push(&mut self, a: Adjacent) {
        self.len += 1;
        match self.chunks.last_mut() {
            Some(last) if last.len() < CHUNK => {
                let last = Arc::make_mut(last);
                if last.len() == last.capacity() {
                    last.reserve_exact(last.len() / 2);
                }
                last.push(a);
            }
            _ => self.chunks.push(Arc::new(vec![a])),
        }
    }

    /// Searches from the end, see [`AdjacencyList::remove`].
    fn remove(&mut self, rel: RelId) {
        let found = self.chunks.iter().enumerate().rev().find_map(|(c, chunk)| Some((c, position(chunk, rel)?)));
        let Some((c, i)) = found else { return };
        self.len -= 1;
        let left = self.chunks[c].len() - 1;
        if left == 0 {
            self.chunks.remove(c);
            return;
        }
        Arc::make_mut(&mut self.chunks[c]).remove(i);
        // a list that shrinks must not keep many blocks with little in them
        if left < CHUNK / 4 && c + 1 < self.chunks.len() && left + self.chunks[c + 1].len() <= CHUNK / 2 {
            let next = self.chunks.remove(c + 1);
            Arc::make_mut(&mut self.chunks[c]).extend_from_slice(&next);
        }
    }
}

fn position(list: &[Adjacent], rel: RelId) -> Option<usize> {
    list.iter().rposition(|a| a.rel() == rel)
}

impl AdjacencyList {
    pub fn push(&mut self, a: Adjacent) {
        match self {
            AdjacencyList::Empty => *self = AdjacencyList::One(a),
            AdjacencyList::One(first) => *self = AdjacencyList::Few([*first, a].into()),
            AdjacencyList::Few(list) if list.len() < FEW => {
                *self = AdjacencyList::Few(list.iter().copied().chain([a]).collect::<Vec<_>>().into());
            }
            AdjacencyList::Few(list) => {
                let mut all = Chunks { len: list.len(), chunks: vec![Arc::new(list.to_vec())] };
                all.push(a);
                *self = AdjacencyList::Many(Arc::new(all));
            }
            AdjacencyList::Many(list) => Arc::make_mut(list).push(a),
        }
    }

    /// Removes `rel`, keeping the order. Searches from the end: undoing a load
    /// and deleting a whole node both remove the newest first, which makes
    /// each removal constant time however many relationships there are.
    pub fn remove(&mut self, rel: RelId) {
        let few = |list: Vec<Adjacent>| match list[..] {
            [] => AdjacencyList::Empty,
            [a] => AdjacencyList::One(a),
            _ => AdjacencyList::Few(list.into()),
        };
        match self {
            AdjacencyList::One(a) if a.rel() == rel => *self = AdjacencyList::Empty,
            AdjacencyList::Empty | AdjacencyList::One(_) => {}
            AdjacencyList::Few(list) => {
                if let Some(i) = position(list, rel) {
                    *self = few([&list[..i], &list[i + 1..]].concat());
                }
            }
            AdjacencyList::Many(list) => {
                Arc::make_mut(list).remove(rel);
                if list.len <= FEW / 2 {
                    *self = few(self.view().iter().copied().collect());
                }
            }
        }
    }

    #[inline]
    pub fn view(&self) -> Adjacents<'_> {
        let (first, rest): (&[Adjacent], &[_]) = match self {
            AdjacencyList::Few(list) => (list, &[]),
            AdjacencyList::One(a) => (std::slice::from_ref(a), &[]),
            AdjacencyList::Empty => (&[], &[]),
            AdjacencyList::Many(list) => return Adjacents { first: &[], rest: &list.chunks, len: list.len },
        };
        Adjacents { first, rest, len: first.len() }
    }
}

/// The relationships of a node in one direction, in creation order.
#[derive(Debug, Clone, Copy)]
pub struct Adjacents<'a> {
    first: &'a [Adjacent],
    rest: &'a [Arc<Vec<Adjacent>>],
    len: usize,
}

impl<'a> Adjacents<'a> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Calls `f` with each relationship until it returns an error. Faster than
    /// the iterator, which asks after each one whether its block is over.
    #[inline]
    pub fn try_for_each<E>(&self, mut f: impl FnMut(&'a Adjacent) -> Result<(), E>) -> Result<(), E> {
        // one loop only, with one call to `f`: with two it would not be inlined
        let (mut block, mut rest) = (self.first, self.rest.iter());
        loop {
            for a in block {
                f(a)?;
            }
            match rest.next() {
                Some(next) => block = next,
                None => return Ok(()),
            }
        }
    }

    /// Whether `f` holds for any relationship.
    #[inline(always)]
    pub fn any(&self, f: impl Fn(&Adjacent) -> bool) -> bool {
        let (mut block, mut rest) = (self.first, self.rest.iter());
        loop {
            if block.iter().any(&f) {
                return true;
            }
            match rest.next() {
                Some(next) => block = next,
                None => return false,
            }
        }
    }

    #[inline]
    pub fn iter(&self) -> AdjacentsIter<'a> {
        AdjacentsIter { block: self.first.iter(), rest: self.rest.iter() }
    }
}

impl<'a> IntoIterator for Adjacents<'a> {
    type Item = &'a Adjacent;
    type IntoIter = AdjacentsIter<'a>;

    fn into_iter(self) -> AdjacentsIter<'a> {
        self.iter()
    }
}

#[derive(Debug, Clone)]
pub struct AdjacentsIter<'a> {
    block: std::slice::Iter<'a, Adjacent>,
    rest: std::slice::Iter<'a, Arc<Vec<Adjacent>>>,
}

impl<'a> Iterator for AdjacentsIter<'a> {
    type Item = &'a Adjacent;

    #[inline]
    fn next(&mut self) -> Option<&'a Adjacent> {
        loop {
            if let Some(a) = self.block.next() {
                return Some(a);
            }
            self.block = self.rest.next()?.iter();
        }
    }

    #[inline]
    fn fold<B, F: FnMut(B, &'a Adjacent) -> B>(mut self, init: B, mut f: F) -> B {
        let (mut block, mut acc) = (self.block, init);
        loop {
            for a in block {
                acc = f(acc, a);
            }
            match self.rest.next() {
                Some(next) => block = next.iter(),
                None => return acc,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random changes give the same as a `Vec`, at every size, and copies made
    /// on the way keep what they had.
    #[test]
    fn behaves_like_a_list_and_copies_do_not_change() {
        let (mut list, mut model) = (AdjacencyList::default(), Vec::new());
        let mut copies = Vec::new();
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let same = |list: &AdjacencyList, model: &[Adjacent]| {
            assert_eq!(list.view().len(), model.len());
            assert!(list.view().iter().eq(model), "by next");
            let mut seen = Vec::new();
            let all = list.view().try_for_each(|a| {
                seen.push(*a);
                Ok::<_, ()>(())
            });
            assert!(all.is_ok());
            assert_eq!(seen, model);
            assert_eq!(list.view().any(|a| Some(a) == model.last()), !model.is_empty());
            assert_eq!(list.view().iter().fold(0, |n, a| n * 31 % 1_000_003 + a.rel()), {
                model.iter().fold(0, |n, a| n * 31 % 1_000_003 + a.rel())
            });
        };
        for step in 0..12_000_u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if model.is_empty() || (x >> 40) % 10 < if step % 6_000 < 3_500 { 8 } else { 1 } {
                let a = Adjacent::new(step, x % 1_000, 1);
                list.push(a);
                model.push(a);
            } else {
                let i = (x >> 8) as usize % model.len();
                list.remove(model.remove(i).rel());
            }
            if step % 97 == 0 || model.len() < 150 {
                same(&list, &model);
            }
            if step % 500 == 0 {
                copies.push((list.clone(), model.clone()));
            }
        }
        copies.iter().for_each(|(list, model)| same(list, model));
        assert_eq!(std::mem::size_of::<AdjacencyList>(), 24);
    }
}
