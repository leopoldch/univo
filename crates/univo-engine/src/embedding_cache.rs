//! Finder-scoped cache for normalized semantic texts. FIFO eviction, no disk
//! state and no Python references. Model identity is verified in full.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use univo_core::{Error, Result};
use univo_embed::ModelDescriptor;

pub(crate) type Row = Option<Arc<[f32]>>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: usize,
    pub misses: usize,
    pub evictions: usize,
    pub entries: usize,
    /// Conservative retained allocation estimate, not process RSS.
    pub bytes: usize,
    pub max_bytes: usize,
}

#[derive(Debug)]
struct Entry {
    row: Row,
    bytes: usize,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<Arc<str>, Entry>,
    order: VecDeque<Arc<str>>,
    payload_bytes: usize,
    table_capacity: usize,
    minimum_container_bytes: usize,
    hits: usize,
    misses: usize,
    evictions: usize,
}

impl State {
    fn bytes(&self) -> usize {
        // Track allocation high-water capacity: removals create tombstones
        // and can reduce HashMap::capacity() without freeing its allocation.
        // Two slots per allocation capacity conservatively cover hash-table
        // load factor, control bytes and alignment. Arc headers/rounding
        // are included in each entry's payload charge.
        self.payload_bytes
            + self.table_capacity * 2 * (size_of::<(Arc<str>, Entry)>() + 1)
            + self.order.capacity() * size_of::<Arc<str>>()
    }

    fn minimum_container_bytes(&mut self) -> usize {
        if self.minimum_container_bytes == 0 {
            // Probe once, using actual standard-library capacities rather
            // than assuming a particular HashMap/VecDeque growth policy.
            let mut empty = Self::default();
            empty.entries.reserve(1);
            empty.table_capacity = empty.entries.capacity();
            empty.order.reserve(1);
            self.minimum_container_bytes = empty.bytes();
        }
        self.minimum_container_bytes
    }

    fn evict(&mut self) {
        if let Some(key) = self.order.pop_front()
            && let Some(entry) = self.entries.remove(&key)
        {
            self.payload_bytes -= entry.bytes;
            self.evictions = self.evictions.saturating_add(1);
        }
    }

    fn insert(&mut self, text: &str, row: Option<&[f32]>, max_bytes: usize) {
        let bytes = entry_bytes(text, row);
        if bytes > max_bytes || self.entries.contains_key(text) {
            return;
        }
        if bytes.saturating_add(self.minimum_container_bytes()) > max_bytes {
            return;
        }
        self.entries.reserve(1);
        self.table_capacity = self.table_capacity.max(self.entries.capacity());
        self.order.reserve(1);
        while !self.entries.is_empty() && self.bytes().saturating_add(bytes) > max_bytes {
            self.evict();
        }
        if self.bytes().saturating_add(bytes) > max_bytes {
            self.entries.shrink_to_fit();
            self.order.shrink_to_fit();
            self.entries.reserve(1);
            self.table_capacity = self.entries.capacity();
            self.order.reserve(1);
        }
        if self.bytes().saturating_add(bytes) > max_bytes {
            // Empty containers may still own allocations after an oversized
            // admission attempt; release those as well.
            if self.entries.is_empty() {
                self.entries = HashMap::new();
                self.table_capacity = 0;
                self.order = VecDeque::new();
            }
            return;
        }
        let key: Arc<str> = text.into();
        self.order.push_back(Arc::clone(&key));
        let row = row.map(Arc::from);
        self.entries.insert(key, Entry { row, bytes });
        self.payload_bytes += bytes;
    }
}

/// Cache identity is the complete model descriptor (including tokenizer and
/// encoding configuration digests). Its only callers encode semantic fields
/// after the current normalizer. Weights, IDs and field paths do not affect
/// inference and deliberately do not partition this cache.
#[derive(Debug)]
pub struct EmbeddingCache {
    model: ModelDescriptor,
    max_bytes: usize,
    state: Mutex<State>,
}

impl EmbeddingCache {
    pub fn new(model: ModelDescriptor, max_bytes: usize) -> Self {
        Self {
            model,
            max_bytes,
            state: Mutex::new(State::default()),
        }
    }

    pub fn model(&self) -> &ModelDescriptor {
        &self.model
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| {
            Error::corrupt_model(&self.model.name(), "the embedding cache lock is poisoned")
        })
    }

    /// # Errors
    /// Returns a typed error if the cache lock is poisoned.
    pub fn stats(&self) -> Result<CacheStats> {
        let state = self.state()?;
        Ok(CacheStats {
            hits: state.hits,
            misses: state.misses,
            evictions: state.evictions,
            entries: state.entries.len(),
            bytes: state.bytes(),
            max_bytes: self.max_bytes,
        })
    }

    pub(crate) fn check_model(&self, model: &ModelDescriptor) -> Result<()> {
        if model != &self.model {
            return Err(Error::model_mismatch(&self.model.name(), &model.name()));
        }
        Ok(())
    }

    /// The retained rows of `texts`, distinct normalized semantic texts of
    /// one field, with their positions in increasing order. A missing row is
    /// a text without any token the model knows.
    pub(crate) fn lookup(&self, texts: &[&str]) -> Result<Vec<(usize, Row)>> {
        let mut state = self.state()?;
        let mut found = Vec::new();
        if !state.entries.is_empty() {
            found.extend(texts.iter().enumerate().filter_map(|(position, text)| {
                let entry = state.entries.get(*text)?;
                Some((position, entry.row.clone()))
            }));
        }
        state.hits = state.hits.saturating_add(found.len());
        state.misses = state.misses.saturating_add(texts.len() - found.len());
        Ok(found)
    }

    /// Retains the rows of `encoded`, in order. Concurrent cold requests may
    /// have encoded the same texts: the first publication stays.
    ///
    /// Eviction is first in, first out, so the entries whose successors fill
    /// the budget alone would not outlive this call: they are counted as
    /// evicted without being copied.
    pub(crate) fn publish(&self, encoded: &[(&str, Option<&[f32]>)]) -> Result<()> {
        if self.max_bytes == 0 {
            return Ok(());
        }
        let mut state = self.state()?;
        let mut following = 0usize;
        let mut first = encoded.len();
        for (text, row) in encoded.iter().rev() {
            let bytes = entry_bytes(text, *row);
            // An entry above the budget is refused and evicts nothing.
            if bytes <= self.max_bytes {
                following = following.saturating_add(bytes);
                if following > self.max_bytes {
                    break;
                }
            }
            first -= 1;
        }
        let passing = encoded[..first]
            .iter()
            .filter(|(text, row)| entry_bytes(text, *row) <= self.max_bytes)
            .count();
        state.evictions = state.evictions.saturating_add(passing);
        for (text, row) in &encoded[first..] {
            state.insert(text, *row, self.max_bytes);
        }
        Ok(())
    }
}

/// What an entry is charged besides its share of the containers.
fn entry_bytes(text: &str, row: Option<&[f32]>) -> usize {
    text.len()
        .saturating_add(row.map_or(0, |row| row.len() * 4))
        .saturating_add(64)
}
