//! An array in chunks that clones of it share: a clone copies only the
//! list of chunks, and a write copies only the chunk it is in, once, if a
//! clone still has it. So the tree of each event costs what changed, not
//! what is in it.

use std::ops::Index;
use std::sync::Arc;

const BITS: usize = 9;
const LEN: usize = 1 << BITS;

#[derive(Clone, Debug)]
pub struct Chunks<T> {
    /// Each full but the last, whose rest is `T::default()`. Boxed, as the
    /// counts of an `Arc` beside 4 KiB take malloc's next size, 17 to 25%
    /// more.
    #[allow(clippy::redundant_allocation)]
    chunks: Vec<Arc<Box<[T; LEN]>>>,
    len: usize,
}

impl<T> Default for Chunks<T> {
    fn default() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }
}

impl<T: Copy + Default> Chunks<T> {
    /// `len` times the default.
    pub fn zeroed(len: usize) -> Self {
        Self::build(len, |_| T::default())
    }

    pub fn build(len: usize, mut f: impl FnMut(usize) -> T) -> Self {
        let chunks = (0..len.div_ceil(LEN))
            .map(|c| {
                Arc::new(Box::new(std::array::from_fn(|i| {
                    let at = (c << BITS) + i;
                    if at < len { f(at) } else { T::default() }
                })))
            })
            .collect();
        Self { chunks, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, i: usize) -> Option<T> {
        (i < self.len).then(|| self[i])
    }

    pub fn push(&mut self, value: T) {
        if self.len & (LEN - 1) == 0 {
            self.chunks.push(Arc::new(Box::new([T::default(); LEN])));
        }
        self.len += 1;
        *self.at(self.len - 1) = value;
    }

    /// Element `i`, to write: copies its chunk if a clone shares it.
    pub fn at(&mut self, i: usize) -> &mut T {
        assert!(i < self.len);
        &mut Arc::make_mut(&mut self.chunks[i >> BITS])[i & (LEN - 1)]
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.chunks.iter().flat_map(|c| c.iter()).take(self.len)
    }
}

impl<T> Index<usize> for Chunks<T> {
    type Output = T;

    fn index(&self, i: usize) -> &T {
        assert!(i < self.len);
        &self.chunks[i >> BITS][i & (LEN - 1)]
    }
}

impl<T: Copy + Default> FromIterator<T> for Chunks<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        let mut all = Self::default();
        items.into_iter().for_each(|t| all.push(t));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clone written to, at both ends of a chunk and in the last one,
    /// leaves the original as it was.
    #[test]
    fn a_write_to_a_clone_leaves_the_original() {
        let old: Vec<usize> = (0..1500).collect();
        let mut original = Chunks::default();
        old.iter().for_each(|&i| original.push(i));
        let mut clone = original.clone();
        let mut new = old.clone();
        for i in [0, 511, 512, 1499] {
            *clone.at(i) = i + 10_000;
            new[i] = i + 10_000;
        }
        let all = |c: &Chunks<usize>| c.iter().copied().collect::<Vec<_>>();
        assert_eq!((all(&original), all(&clone)), (old, new));
    }
}
