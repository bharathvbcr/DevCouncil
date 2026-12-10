//! Pure-Rust Roaring Bitmap for compact integer set tracking across sparse and dense ID ranges.

use serde::{Deserialize, Serialize};

const ARRAY_LIMIT: usize = 4096;
const BITSET_WORDS: usize = 1024; // 1024 * 64 = 65536 bits

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Container {
    Array(Vec<u16>),
    Bitset(Vec<u64>),
}

impl Container {
    fn new_array() -> Self {
        Container::Array(Vec::new())
    }

    fn insert(&mut self, val: u16) -> bool {
        match self {
            Container::Array(arr) => match arr.binary_search(&val) {
                Ok(_) => false,
                Err(idx) => {
                    arr.insert(idx, val);
                    if arr.len() > ARRAY_LIMIT {
                        let mut words = vec![0u64; BITSET_WORDS];
                        for &v in arr.iter() {
                            let w = (v as usize) / 64;
                            let b = (v as usize) % 64;
                            words[w] |= 1u64 << b;
                        }
                        *self = Container::Bitset(words);
                    }
                    true
                }
            },
            Container::Bitset(words) => {
                let w = (val as usize) / 64;
                let b = (val as usize) % 64;
                let mask = 1u64 << b;
                if words[w] & mask == 0 {
                    words[w] |= mask;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn remove(&mut self, val: u16) -> bool {
        match self {
            Container::Array(arr) => {
                if let Ok(idx) = arr.binary_search(&val) {
                    arr.remove(idx);
                    true
                } else {
                    false
                }
            }
            Container::Bitset(words) => {
                let w = (val as usize) / 64;
                let b = (val as usize) % 64;
                let mask = 1u64 << b;
                if words[w] & mask != 0 {
                    words[w] &= !mask;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn contains(&self, val: u16) -> bool {
        match self {
            Container::Array(arr) => arr.binary_search(&val).is_ok(),
            Container::Bitset(words) => {
                let w = (val as usize) / 64;
                let b = (val as usize) % 64;
                (words[w] & (1u64 << b)) != 0
            }
        }
    }

    fn cardinality(&self) -> usize {
        match self {
            Container::Array(arr) => arr.len(),
            Container::Bitset(words) => words.iter().map(|w| w.count_ones() as usize).sum(),
        }
    }

    fn for_each<F>(&self, high: u16, f: &mut F)
    where
        F: FnMut(u32),
    {
        let prefix = (high as u32) << 16;
        match self {
            Container::Array(arr) => {
                for &low in arr {
                    f(prefix | (low as u32));
                }
            }
            Container::Bitset(words) => {
                for (w_idx, &word) in words.iter().enumerate() {
                    if word != 0 {
                        let mut temp = word;
                        let base_low = (w_idx as u32) * 64;
                        while temp != 0 {
                            let tz = temp.trailing_zeros();
                            f(prefix | (base_low + tz));
                            temp &= temp - 1;
                        }
                    }
                }
            }
        }
    }
}

/// Roaring Bitmap for efficient integer set tracking across sparse and dense ID ranges.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoaringBitmap {
    chunks: Vec<(u16, Container)>,
}

impl RoaringBitmap {
    pub fn new() -> Self {
        Self { chunks: Vec::new() }
    }

    pub fn insert(&mut self, val: u32) -> bool {
        let high = (val >> 16) as u16;
        let low = (val & 0xFFFF) as u16;

        match self.chunks.binary_search_by_key(&high, |(h, _)| *h) {
            Ok(idx) => self.chunks[idx].1.insert(low),
            Err(idx) => {
                let mut container = Container::new_array();
                container.insert(low);
                self.chunks.insert(idx, (high, container));
                true
            }
        }
    }

    pub fn remove(&mut self, val: u32) -> bool {
        let high = (val >> 16) as u16;
        let low = (val & 0xFFFF) as u16;

        if let Ok(idx) = self.chunks.binary_search_by_key(&high, |(h, _)| *h) {
            let removed = self.chunks[idx].1.remove(low);
            if self.chunks[idx].1.cardinality() == 0 {
                self.chunks.remove(idx);
            }
            removed
        } else {
            false
        }
    }

    pub fn contains(&self, val: u32) -> bool {
        let high = (val >> 16) as u16;
        let low = (val & 0xFFFF) as u16;

        if let Ok(idx) = self.chunks.binary_search_by_key(&high, |(h, _)| *h) {
            self.chunks[idx].1.contains(low)
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.chunks.iter().map(|(_, c)| c.cardinality()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn for_each<F>(&self, mut f: F)
    where
        F: FnMut(u32),
    {
        for (high, container) in &self.chunks {
            container.for_each(*high, &mut f);
        }
    }

    pub fn to_vec(&self) -> Vec<u32> {
        let mut result = Vec::with_capacity(self.len());
        self.for_each(|val| result.push(val));
        result
    }
}
