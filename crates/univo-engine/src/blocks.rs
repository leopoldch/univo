//! The dense lane of all-pairs reports, a block of queries at a time.
//!
//! Each all-pairs query scans every later vector of its partition. One query
//! at a time, a large partition streams all its vectors from memory for
//! every query, and memory bandwidth bounds the scan, whatever the threads.
//! A block of consecutive queries of one partition reads each later vector
//! once and compares it with every query of the block, with the arithmetic
//! of [`univo_core::dot`]: the candidates are the ones the per-query scan
//! finds, bit for bit.
//!
//! In a large report, each field is first sketched ([`crate::sketch`]): a
//! row's sketch, a quarter of the row or less, rules out most queries of
//! the block, and only the pairs it admits are compared on the rows.

use std::collections::HashMap;

use univo_core::{
    Result, SKETCH_GROUP, SketchGroup, dot, dots_reaching, partition_fingerprint, rest_norm,
    rounding_margin,
};
use univo_simd::{CodeGroup, GROUP, Hit};

use crate::SearchIndex;
use crate::codes::CodeSketch;
use crate::search::lane_threshold;
use crate::sketch::DenseSketch;
use crate::vectors::FieldVectors;

/// Queries per block: their vectors, 1 KiB each at 256 dimensions, stay in
/// a core's cache while the partition streams past them.
pub(crate) const QUERY_BLOCK: usize = 64;

/// Candidates a block may hold, over all its queries and semantic fields:
/// 4 MiB of slots per worker, before the spare capacity of their vectors.
/// A block that would hold more is split in two and recomputed, down to one
/// query, which holds what the per-query scan held and may exceed it.
pub(crate) const DENSE_BLOCK_BUDGET: usize = 1 << 20;

/// One query's dense candidates: for each semantic field, the slots found.
pub(crate) type DenseCandidates = [Vec<u32>];

/// The dense candidates of a block.
pub(crate) enum Dense {
    /// The dense lane does not apply: no semantic field, approximate
    /// retrieval or an exhaustive search.
    NotApplicable,
    /// For each query, for each semantic field, the slots it found.
    Found(Vec<Vec<Vec<u32>>>),
    /// The block found more candidates than its budget.
    OverBudget,
}

/// A query of the block with an embedding for the field being scanned.
struct Member<'a> {
    index: usize,
    slot: usize,
    /// Row of the vector in its field.
    row: usize,
    vector: &'a [f32],
    /// Norm of the dimensions after the prefix [`dots_reaching`] reads
    /// first, 0 without a prefix: the kernel then reads no norm.
    rest: f32,
}

/// The queries of `block` with an embedding in `vectors`, in order.
fn members<'a>(block: &[usize], vectors: &'a FieldVectors, prefix: usize) -> Vec<Member<'a>> {
    block
        .iter()
        .enumerate()
        .filter_map(|(index, &slot)| {
            let vector = vectors.get(slot)?;
            Some(Member {
                index,
                slot,
                row: vectors.rows[slot]? as usize,
                vector,
                rest: if prefix == 0 {
                    0.0
                } else {
                    rest_norm(vector, prefix)
                },
            })
        })
        .collect()
}

/// Chunks of eight dimensions read before deciding whether a row can reach
/// the threshold for any query of a group: half of them. On ROR names with
/// the default model, about four rows in five are then skipped at 0.8.
fn prefix_chunks(dimension: usize) -> usize {
    dimension / 16
}

impl SearchIndex {
    /// `queries`, in increasing slot order, cut into blocks of at most
    /// [`QUERY_BLOCK`] queries of one partition.
    pub(crate) fn query_blocks(&self, queries: &[usize]) -> Vec<Vec<usize>> {
        let records = self.store().records();
        let mut partitions: HashMap<u64, Vec<usize>> = HashMap::new();
        for &slot in queries {
            partitions
                .entry(partition_fingerprint(&records[slot]))
                .or_default()
                .push(slot);
        }
        partitions
            .into_values()
            .flat_map(|slots| {
                slots
                    .chunks(QUERY_BLOCK)
                    .map(<[usize]>::to_vec)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The sketch of each semantic field, for the blocks of one report over
    /// `queries` records; none when the dense lane does not apply. A field
    /// is sketched when the pairs the report compares, among the active
    /// records of each partition, pay for projecting its rows, those of
    /// removed records included.
    pub(crate) fn dense_sketches(&self, queries: usize, exhaustive: bool) -> DenseSketches {
        let Some(vectors) = self.vectors.as_ref() else {
            return Vec::new();
        };
        if exhaustive || self.ann_options.is_some() {
            return Vec::new();
        }
        let enough = |pairs: usize, rows: usize| {
            pairs
                >= self
                    .dense_sketch_pairs
                    .saturating_mul(queries.max(rows).max(1))
        };
        // All the active records in one partition bound the pairs from
        // above: a small report over a large index stops here.
        let active = self.store().active_len();
        if !enough(active.saturating_mul(active) / 2, 0) {
            return Vec::new();
        }
        let pairs = self
            .partitions
            .values()
            .map(|slots| {
                let active = slots
                    .iter()
                    .filter(|&&slot| self.store().is_active(slot as usize))
                    .count();
                active.saturating_mul(active) / 2
            })
            .fold(0, usize::saturating_add);
        self.semantic
            .iter()
            .map(|&field| {
                let vectors = vectors.field(field)?;
                let rows = vectors.data.len() / vectors.dimension().max(1);
                enough(pairs, rows)
                    .then(|| Sketch::new(vectors, univo_simd::scan_is_fast()))
                    .flatten()
            })
            .collect()
    }

    /// Hands each query of `block` to `visit` with its dense candidates,
    /// or `None` for the dense lane's own scan, in slot order. Blocks over
    /// [`DENSE_BLOCK_BUDGET`] are split in two, so a block holds at most the
    /// budget or one query's candidates.
    pub(crate) fn for_each_in_block(
        &self,
        block: &[usize],
        min_score: f32,
        exhaustive: bool,
        sketches: &DenseSketches,
        visit: &mut dyn FnMut(usize, Option<&DenseCandidates>) -> Result<()>,
    ) -> Result<()> {
        let budget = if block.len() > 1 {
            self.dense_block_budget
        } else {
            usize::MAX
        };
        match self.dense_block(block, min_score, exhaustive, budget, sketches) {
            Dense::NotApplicable => block.iter().try_for_each(|&slot| visit(slot, None)),
            Dense::Found(found) => block
                .iter()
                .zip(&found)
                .try_for_each(|(&slot, dense)| visit(slot, Some(dense))),
            Dense::OverBudget => {
                let (first, second) = block.split_at(block.len() / 2);
                self.for_each_in_block(first, min_score, exhaustive, sketches, visit)?;
                self.for_each_in_block(second, min_score, exhaustive, sketches, visit)
            }
        }
    }

    /// For each query of `block` (increasing slots of one partition) and
    /// each semantic field, the later active slots whose similarity reaches
    /// the lane threshold of `min_score`: what the dense lane finds for each
    /// query alone, unless they exceed `budget` candidates in all.
    pub(crate) fn dense_block(
        &self,
        block: &[usize],
        min_score: f32,
        exhaustive: bool,
        budget: usize,
        sketches: &DenseSketches,
    ) -> Dense {
        let Some(vectors) = self.vectors.as_ref() else {
            return Dense::NotApplicable;
        };
        if exhaustive || self.ann_options.is_some() || block.is_empty() {
            return Dense::NotApplicable;
        }
        let threshold = lane_threshold(min_score);
        let mut held = 0usize;
        let mut found = vec![vec![Vec::new(); self.semantic.len()]; block.len()];
        let partition = self.partition(&self.store().records()[block[0]]);
        for (position, &field) in self.semantic.iter().enumerate() {
            let Some(field_vectors) = vectors.field(field) else {
                continue;
            };
            let prefix = prefix_chunks(field_vectors.dimension());
            let members = members(block, field_vectors, prefix);
            let Some(first) = members.first() else {
                continue;
            };
            let start = partition.partition_point(|&slot| (slot as usize) <= first.slot);
            if let Some(sketch) = sketches.get(position).and_then(Option::as_ref) {
                let scan = Sketched {
                    vectors: field_vectors,
                    members: &members,
                    threshold,
                };
                let rows = &partition[start..];
                let mut keep = |member: usize, slot| found[member][position].push(slot);
                let within = match sketch {
                    Sketch::Codes(sketch) => {
                        self.coded_rows(&scan, sketch, rows, budget, &mut held, &mut keep)
                    }
                    Sketch::Floats(sketch) => {
                        self.sketched_rows(&scan, sketch, rows, budget, &mut held, &mut keep)
                    }
                };
                if !within {
                    return Dense::OverBudget;
                }
                continue;
            }
            // Members before `ready` precede the current row: they scan it.
            let mut ready = 0;
            for &row_slot in &partition[start..] {
                let slot = row_slot as usize;
                if !self.store().is_active(slot) {
                    continue;
                }
                let Some(row) = field_vectors.get(slot) else {
                    continue;
                };
                while ready < members.len() && members[ready].slot < slot {
                    ready += 1;
                }
                if held > budget {
                    return Dense::OverBudget;
                }
                let (eights, rest) = members[..ready].as_chunks::<8>();
                let row_rest = if eights.is_empty() || prefix == 0 {
                    0.0
                } else {
                    rest_norm(row, prefix)
                };
                for group in eights {
                    // Exact: a group is skipped only when no query can reach
                    // the threshold, and computed otherwise as `dots` does.
                    let Some(similarities) = dots_reaching(
                        group.each_ref().map(|member| member.vector),
                        group.each_ref().map(|member| member.rest),
                        row,
                        row_rest,
                        prefix,
                        threshold,
                    ) else {
                        continue;
                    };
                    for (member, similarity) in group.iter().zip(similarities) {
                        if similarity.clamp(0.0, 1.0) >= threshold {
                            found[member.index][position].push(row_slot);
                            held += 1;
                        }
                    }
                }
                for member in rest {
                    if dot(member.vector, row).clamp(0.0, 1.0) >= threshold {
                        found[member.index][position].push(row_slot);
                        held += 1;
                    }
                }
            }
        }
        if held > budget {
            return Dense::OverBudget;
        }
        Dense::Found(found)
    }

    /// The scan of [`Self::dense_block`] for one sketched field: hands
    /// `keep` each member and later row whose similarity reaches the
    /// threshold, in the same order, counting them in `held`, and stops
    /// with `false` at the row that finds `held` above `budget`.
    fn sketched_rows(
        &self,
        scan: &Sketched<'_>,
        sketch: &DenseSketch,
        rows: &[u32],
        budget: usize,
        held: &mut usize,
        keep: &mut dyn FnMut(usize, u32),
    ) -> bool {
        let Sketched {
            vectors,
            members,
            threshold,
        } = *scan;
        let dimension = vectors.dimension();
        let margin = rounding_margin(dimension);
        let groups: Vec<SketchGroup> = members
            .chunks(SKETCH_GROUP)
            .map(|group| {
                let sketches: Vec<_> = group.iter().map(|member| sketch.row(member.row)).collect();
                SketchGroup::new(&sketches)
            })
            .collect();
        let mut ready = 0;
        for &row_slot in rows {
            let slot = row_slot as usize;
            if !self.store().is_active(slot) {
                continue;
            }
            let Some(row) = vectors.rows[slot] else {
                continue;
            };
            let row = row as usize;
            while ready < members.len() && members[ready].slot < slot {
                ready += 1;
            }
            if *held > budget {
                return false;
            }
            let (coordinates, rest) = sketch.row(row);
            for (group, first) in groups[..ready.div_ceil(SKETCH_GROUP)]
                .iter()
                .zip((0..).step_by(SKETCH_GROUP))
            {
                // The members of the group that precede the row.
                let ahead = u8::MAX >> (SKETCH_GROUP - (ready - first).min(SKETCH_GROUP));
                let mut reaching = group.reaching(coordinates, rest, threshold, margin) & ahead;
                while reaching != 0 {
                    let member = &members[first + reaching.trailing_zeros() as usize];
                    reaching &= reaching - 1;
                    let vector = &vectors.data[row * dimension..(row + 1) * dimension];
                    if dot(member.vector, vector).clamp(0.0, 1.0) >= threshold {
                        keep(member.index, row_slot);
                        *held += 1;
                    }
                }
            }
        }
        true
    }

    /// [`Self::sketched_rows`] with int8 sketches, [`PICKED`] rows at a time.
    fn coded_rows(
        &self,
        scan: &Sketched<'_>,
        sketch: &CodeSketch,
        rows: &[u32],
        budget: usize,
        held: &mut usize,
        keep: &mut dyn FnMut(usize, u32),
    ) -> bool {
        let Sketched {
            vectors,
            members,
            threshold,
        } = *scan;
        let dimension = vectors.dimension();
        let limits = CodeSketch::limits(threshold, rounding_margin(dimension));
        let groups: Vec<CodeGroup> = members
            .chunks(GROUP)
            .map(|group| {
                let queries: Vec<_> = group.iter().map(|m| sketch.query(m.vector)).collect();
                CodeGroup::new(&queries)
            })
            .collect();
        let mut slots: Vec<u32> = Vec::with_capacity(PICKED);
        let mut picked: Vec<u32> = Vec::with_capacity(PICKED);
        let mut hits: Vec<Hit> = Vec::new();
        for rows in rows.chunks(PICKED) {
            slots.clear();
            picked.clear();
            for &slot in rows {
                if self.store().is_active(slot as usize)
                    && let Some(row) = vectors.rows[slot as usize]
                {
                    slots.push(slot);
                    picked.push(row);
                }
            }
            hits.clear();
            univo_simd::scan(&groups, &sketch.rows, limits, &picked, &mut hits);
            for hit in &hits {
                let (slot, row) = (
                    slots[hit.position as usize],
                    picked[hit.position as usize] as usize,
                );
                let vector = &vectors.data[row * dimension..(row + 1) * dimension];
                let mut queries = hit.queries;
                while queries != 0 {
                    let query = queries.trailing_zeros() as usize;
                    queries &= queries - 1;
                    let member = &members[hit.group as usize * GROUP + query];
                    // The members of the block are compared with later rows.
                    if member.slot < slot as usize
                        && dot(member.vector, vector).clamp(0.0, 1.0) >= threshold
                    {
                        keep(member.index, slot);
                        *held += 1;
                    }
                }
                if *held > budget {
                    return false;
                }
            }
        }
        true
    }
}

/// Rows compared with a block between two looks at what they found.
const PICKED: usize = 256;

/// The sketch of a field, in the form that is fastest on this CPU.
#[derive(Debug)]
pub(crate) enum Sketch {
    Codes(CodeSketch),
    Floats(DenseSketch),
}

impl Sketch {
    /// The sketch of `vectors`, on int8 codes when `codes` is set and the
    /// field allows it; `None` when it allows no sketch.
    fn new(vectors: &FieldVectors, codes: bool) -> Option<Self> {
        codes
            .then(|| CodeSketch::new(vectors))
            .flatten()
            .map(Self::Codes)
            .or_else(|| DenseSketch::new(vectors).map(Self::Floats))
    }
}

/// The sketch of each semantic field, in the order of the fields; `None`
/// for a field without one, and empty when no field is sketched.
pub(crate) type DenseSketches = Vec<Option<Sketch>>;

/// One sketched field of a block: its rows and the queries.
#[derive(Clone, Copy)]
struct Sketched<'a> {
    vectors: &'a FieldVectors,
    members: &'a [Member<'a>],
    threshold: f32,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use univo_core::{FieldPath, Map, Schema, Text, TextMode, Value, prepare};
    use univo_embed::{Embedder, Embeddings, ModelDescriptor, ModelSource};

    use super::{Dense, DenseSketches, QUERY_BLOCK, Sketch};
    use crate::SearchIndex;

    /// Every text gets the same unit vector: every pair matches.
    struct Constant(ModelDescriptor);

    impl Embedder for Constant {
        fn descriptor(&self) -> &ModelDescriptor {
            &self.0
        }

        fn encode_batch(&self, texts: &[&str]) -> univo_core::Result<Embeddings> {
            Embeddings::new("constant", vec![0.5; texts.len() * 4], 4)
        }
    }

    const FIELDS: usize = 8;

    fn index(records: usize) -> SearchIndex {
        let mut builder = Schema::builder();
        for field in 0..FIELDS {
            builder = builder.text(
                FieldPath::parse(&format!("f{field}")).unwrap(),
                Text {
                    mode: TextMode::Semantic,
                    ..Text::default()
                },
            );
        }
        let schema = builder.build().unwrap();
        let prepared = (0..records)
            .map(|row| {
                let entries = (0..FIELDS)
                    .map(|field| (format!("f{field}"), Value::Str(format!("text {row}"))))
                    .collect();
                prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
            })
            .collect();
        let model: Arc<dyn Embedder> = Arc::new(Constant(ModelDescriptor {
            source: ModelSource::Local {
                path: "constant".into(),
                files: Vec::new(),
            },
            dimension: 4,
            backend: "constant",
        }));
        let mut index = SearchIndex::new(schema, records, Some(model)).unwrap();
        index.add(prepared).unwrap();
        index
    }

    #[test]
    fn a_block_over_its_budget_is_refused() {
        let index = index(500);
        let block: Vec<usize> = (0..QUERY_BLOCK).collect();
        // Every query matches every later record on every field.
        let all: usize = block.iter().map(|&slot| (499 - slot) * FIELDS).sum();
        let Dense::Found(found) = index.dense_block(&block, 0.8, false, all, &Vec::new()) else {
            panic!("the exact budget suffices");
        };
        let held: usize = found.iter().flatten().map(Vec::len).sum();
        assert_eq!(held, all);
        for budget in [0, 100, all - 1] {
            assert!(matches!(
                index.dense_block(&block, 0.8, false, budget, &Vec::new()),
                Dense::OverBudget
            ));
        }
    }

    #[test]
    fn split_blocks_visit_every_query_once_in_order() {
        let index = index(300).with_dense_block_budget(10);
        let block: Vec<usize> = (0..QUERY_BLOCK).collect();
        let mut visited = Vec::new();
        index
            .for_each_in_block(&block, 0.8, false, &Vec::new(), &mut |slot, dense| {
                let dense = dense.expect("dense candidates");
                // Down to one query, which holds all its candidates.
                assert_eq!(
                    dense.iter().map(Vec::len).sum::<usize>(),
                    (299 - slot) * FIELDS
                );
                visited.push(slot);
                Ok(())
            })
            .unwrap();
        assert_eq!(visited, block);
    }

    const WIDE: usize = 96;

    /// Unit vectors of [`WIDE`] values: the first word of a text draws a
    /// direction, the whole text a deviation from it, so that texts sharing
    /// their first word are close.
    struct Clustered(ModelDescriptor);

    impl Embedder for Clustered {
        fn descriptor(&self) -> &ModelDescriptor {
            &self.0
        }

        fn encode_batch(&self, texts: &[&str]) -> univo_core::Result<Embeddings> {
            let draw = |text: &str| {
                let mut state = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
                }) | 1;
                move || {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    f32::from(u16::try_from(state % 2001).unwrap()) / 1000.0 - 1.0
                }
            };
            let mut data = Vec::with_capacity(texts.len() * WIDE);
            for text in texts {
                let (mut center, mut deviation) =
                    (draw(text.split(' ').next().unwrap()), draw(text));
                let vector: Vec<f32> = (0..WIDE).map(|_| center() + 0.45 * deviation()).collect();
                let norm = univo_core::dot(&vector, &vector).sqrt();
                data.extend(vector.iter().map(|value| value / norm));
            }
            Embeddings::new("clustered", data, WIDE)
        }
    }

    /// Two partitions of unequal sizes, repeated texts, records without a
    /// text and removed records.
    fn clustered(records: i64) -> SearchIndex {
        let schema = Schema::builder()
            .id_field(FieldPath::parse("id").unwrap())
            .partition_by(FieldPath::parse("part").unwrap())
            .text(
                FieldPath::parse("text").unwrap(),
                Text {
                    mode: TextMode::Semantic,
                    ..Text::default()
                },
            )
            .build()
            .unwrap();
        let prepared = (0..records)
            .map(|id| {
                let mut entries = vec![
                    ("id".to_owned(), Value::Int(id)),
                    ("part".to_owned(), Value::Int(i64::from(id % 5 == 0))),
                ];
                if id % 13 != 0 {
                    let text = format!("w{} v{}", id % 37, id % 301);
                    entries.push(("text".to_owned(), Value::Str(text)));
                }
                prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
            })
            .collect();
        let model: Arc<dyn Embedder> = Arc::new(Clustered(ModelDescriptor {
            source: ModelSource::Local {
                path: "clustered".into(),
                files: Vec::new(),
            },
            dimension: WIDE,
            backend: "clustered",
        }));
        let mut index = SearchIndex::new(schema, 10_000, Some(model)).unwrap();
        index.add(prepared).unwrap();
        let removed: Vec<_> = (0..records)
            .step_by(17)
            .map(univo_core::RecordId::Int)
            .collect();
        index.remove(&removed).unwrap();
        index
    }

    #[test]
    fn sketched_blocks_find_what_unsketched_blocks_find() {
        let index = clustered(1500).with_dense_sketch_pairs(0);
        let queries: Vec<usize> = index.store().active_slots().collect();
        assert!(matches!(
            index.dense_sketches(queries.len(), false).as_slice(),
            [Some(_)]
        ));
        // Both forms, whatever the CPU: the int8 scan has a portable version.
        let vectors = index
            .vectors
            .as_ref()
            .unwrap()
            .field(index.semantic[0])
            .unwrap();
        let forms: [DenseSketches; 2] = [false, true].map(|codes| {
            let sketch = Sketch::new(vectors, codes).unwrap();
            assert_eq!(matches!(sketch, Sketch::Codes(_)), codes);
            vec![Some(sketch)]
        });
        let (mut candidates, mut sizes) = (0, std::collections::HashSet::new());
        for min_score in [0.3, 0.6, 0.8, 0.95, 1.0] {
            for block in index.query_blocks(&queries) {
                // Blocks cut short leave a group of fewer than eight.
                for block in [&block[..], &block[..block.len().min(11)], &block[..1]] {
                    sizes.insert(block.len());
                    let plain = index.dense_block(block, min_score, false, usize::MAX, &Vec::new());
                    let Dense::Found(plain) = plain else {
                        panic!("the dense lane applies");
                    };
                    candidates += plain.iter().flatten().map(Vec::len).sum::<usize>();
                    let over = |budget, sketches: &DenseSketches| {
                        matches!(
                            index.dense_block(block, min_score, false, budget, sketches),
                            Dense::OverBudget
                        )
                    };
                    let expected = [0, 10].map(|budget| over(budget, &Vec::new()));
                    for sketches in &forms {
                        let Dense::Found(with) =
                            index.dense_block(block, min_score, false, usize::MAX, sketches)
                        else {
                            panic!("the dense lane applies");
                        };
                        assert_eq!(with, plain, "{min_score}");
                        let found = [0, 10].map(|budget| over(budget, sketches));
                        assert_eq!(found, expected, "{min_score}");
                    }
                }
            }
        }
        assert!(candidates > 20_000, "{candidates}");
        assert!(sizes.contains(&QUERY_BLOCK) && sizes.contains(&11) && sizes.contains(&1));
    }

    #[test]
    fn removed_records_do_not_count_towards_a_sketch() {
        // About 680,000 pairs among 1,400 active records and as many rows.
        let mut index = clustered(1500).with_dense_sketch_pairs(200);
        let active = |index: &SearchIndex| index.store().active_slots().count();
        let sketched = |index: &SearchIndex| {
            let sketches = index.dense_sketches(active(index), false);
            sketches.iter().any(Option::is_some)
        };
        assert!(sketched(&index));
        // Half of the records: their pairs no longer pay for every row.
        let half: Vec<_> = (0..1500)
            .filter(|id| id % 2 == 0 && id % 17 != 0)
            .map(univo_core::RecordId::Int)
            .collect();
        index.remove(&half).unwrap();
        assert!(active(&index) > 600);
        assert!(!sketched(&index));
        // A small report over what was a large index.
        let most: Vec<_> = (0..1400)
            .filter(|id| id % 2 == 1 && id % 17 != 0)
            .map(univo_core::RecordId::Int)
            .collect();
        index.remove(&most).unwrap();
        assert!((40..100).contains(&active(&index)));
        assert!(index.dense_sketches(active(&index), false).is_empty());
    }

    #[test]
    fn small_reports_and_other_searches_are_not_sketched() {
        let index = clustered(1500);
        let queries = index.store().active_slots().count();
        // 1,500 records compare far fewer pairs than a sketch is worth.
        assert!(index.dense_sketches(queries, false).is_empty());
        let index = index.with_dense_sketch_pairs(0);
        assert!(index.dense_sketches(queries, true).is_empty());
        assert_eq!(index.dense_sketches(queries, false).len(), 1);
    }
}
