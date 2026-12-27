//! The candidate lanes of a search, one per field, and their union.

use univo_core::{ACRONYM_SIMILARITY, Error, PARTIAL_SIMILARITY, Result};

use super::{Query, SearchIndex, SearchOptions, SearchResult, check_options, lane_threshold};
use crate::dense::extend_within;
use crate::lexical::join::LexicalJoin;

impl SearchIndex {
    /// The join of each lexical index for an all-pairs report at
    /// `min_score`; none when it is exhaustive.
    pub(crate) fn lexical_joins(
        &self,
        min_score: f32,
        exhaustive: bool,
    ) -> Vec<Option<LexicalJoin>> {
        if exhaustive {
            return Vec::new();
        }
        let threshold = lane_threshold(min_score);
        self.lexical
            .iter()
            .map(|index| LexicalJoin::new(index, self.store(), threshold))
            .collect()
    }

    /// The distinct slots the lanes propose for `query`, recording their
    /// counts, truncation and approximation in `result`.
    pub(super) fn candidates(
        &self,
        query: &Query<'_>,
        options: SearchOptions,
        result: &mut SearchResult,
    ) -> Result<Vec<usize>> {
        check_options(options)?;
        if !query.record.is_prepared_with(self.schema()) {
            return Err(Error::schema_mismatch());
        }
        let threshold = lane_threshold(options.min_score);
        let mut candidates: Vec<usize> = Vec::new();

        let exact = self.exact.equal_slots(query.record, query.slot)?;
        result.lanes.exact = exact.len();
        candidates.extend(exact);

        for (position, index) in self.lexical.iter().enumerate() {
            let Some(lane) = query.lane(index.field(), threshold) else {
                continue;
            };
            // The join of a report finds what the index would, and leaves it
            // the queries the work limit may stop.
            let (store, record) = (self.store(), query.record);
            let (entries, from) = (options.max_entries, query.min_slot);
            let joined = query
                .joins
                .and_then(|joins| joins.get(position)?.as_ref())
                .and_then(|join| {
                    join.search_from(index, store, (record, query.slot), lane, entries, from)
                });
            let found = if let Some(found) = joined {
                found
            } else if let Some(Some(lists)) = query.lists.get(position) {
                index.search_lists(lists, store, record, lane, entries, from)?
            } else {
                index.search_from(store, record, lane, entries, from)?
            };
            result.truncated |= found.truncated;
            result.lanes.lexical += found.matches.len();
            candidates.extend(found.matches.iter().map(|found| found.slot));
        }

        if let Some(vectors) = &self.vectors {
            let partition = self.partition(query.record);
            for (position, &field) in self.semantic.iter().enumerate() {
                let (Some(field_vectors), Some(query_vector), Some(lane)) = (
                    vectors.field(field),
                    query.vectors.get(field).copied().flatten(),
                    query.lane(field, threshold),
                ) else {
                    continue;
                };
                if let Some(options) = self.ann_options
                    && let Some((slots, saturated)) = self.ann.candidates(
                        self.store(),
                        (query.record, query_vector),
                        field,
                        lane,
                        options,
                        (query.slot, query.min_slot),
                    )
                {
                    result.approximate = true;
                    result.truncated |= saturated;
                    result.lanes.semantic += slots.len();
                    candidates.extend(slots);
                    continue;
                }
                if let Some(dense) = query.dense {
                    // Found at the search's threshold: at least what the
                    // field's own would find.
                    result.lanes.semantic += dense[position].len();
                    candidates.extend(dense[position].iter().map(|&slot| slot as usize));
                    continue;
                }
                result.lanes.semantic += extend_within(
                    field_vectors,
                    query_vector,
                    // Partitions list slots in increasing order: all-pairs
                    // queries scan only the records after them.
                    partition
                        [partition.partition_point(|&slot| (slot as usize) < query.min_slot)..]
                        .iter()
                        .map(|&slot| slot as usize)
                        .filter(|&slot| self.store().is_active(slot)),
                    lane,
                    &mut candidates,
                );
            }
        }

        for index in &self.values {
            if query.lane(index.field(), threshold).is_some() {
                let lists = index.lists(self.store(), query.record);
                let (read, stopped) = read_lists(&lists, options.max_entries, &mut candidates);
                result.lanes.values += read;
                result.truncated |= stopped;
            }
        }

        for index in &self.acronyms {
            if query
                .lane(index.field(), threshold)
                .is_some_and(|lane| lane <= ACRONYM_SIMILARITY)
            {
                let lists = index.lists(self.store(), query.record);
                let (read, stopped) = read_lists(&lists, options.max_entries, &mut candidates);
                result.lanes.acronyms += read;
                result.truncated |= stopped;
            }
        }

        self.read_contained(query, options, &mut candidates, result);
        candidates.sort_unstable();
        candidates.dedup();
        Ok(candidates)
    }

    /// The records whose text holds the words of the query's, or is held by
    /// it, for reports that take this for a partial likeness.
    fn read_contained(
        &self,
        query: &Query<'_>,
        options: SearchOptions,
        candidates: &mut Vec<usize>,
        result: &mut SearchResult,
    ) {
        let Some(slot) = query.slot else {
            return;
        };
        let threshold = lane_threshold(options.min_score);
        for (field, contained) in query.contained.iter().enumerate() {
            let lane = query.lane(field, threshold);
            if lane.is_some_and(|lane| lane <= PARTIAL_SIMILARITY) {
                let lists = contained.lists(self, (slot, field));
                let (_, stopped) = read_lists(&lists, options.max_entries, candidates);
                result.truncated |= stopped;
            }
        }
    }
}

/// Adds the slots of posting `lists` to `candidates`, `max_entries` at
/// most. Returns the slots read and whether the limit stopped the reading.
fn read_lists(lists: &[&[u32]], max_entries: usize, candidates: &mut Vec<usize>) -> (usize, bool) {
    let mut read = 0usize;
    for slots in lists {
        for &slot in *slots {
            if read == max_entries {
                return (read, true);
            }
            read += 1;
            candidates.push(slot as usize);
        }
    }
    (read, false)
}

#[cfg(test)]
mod tests {
    use univo_core::{FieldPath, Map, RecordId, Schema, Text, Value, prepare};

    use super::*;
    use crate::{GroupOptions, PairReport};

    /// Two text fields over few syllables, some records a typo apart, in one
    /// partition large enough for a join.
    fn index() -> SearchIndex {
        let schema = Schema::builder()
            .id_field(FieldPath::parse("row").unwrap())
            .text(FieldPath::parse("name").unwrap(), Text::default())
            .text(FieldPath::parse("city").unwrap(), Text::default())
            .build()
            .unwrap();
        let syllables = ["ka", "lo", "mi", "ne", "ra", "to", "vi", "sù", "dor", "pel"];
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound as u64).unwrap()
        };
        let mut names: Vec<String> = Vec::new();
        let records = (0..5_000i64)
            .map(|row| {
                let name = if row % 5 == 4 {
                    let mut name: Vec<char> = names[next(names.len())].chars().collect();
                    let at = next(name.len());
                    name[at] = 'x';
                    name.into_iter().collect()
                } else {
                    let mut word = || -> String { (0..3).map(|_| syllables[next(10)]).collect() };
                    format!("{} {}", word(), word())
                };
                names.push(name.clone());
                let city: String = (0..3).map(|_| syllables[next(10)]).collect();
                let value = Map::new(vec![
                    ("row".into(), Value::Int(row)),
                    ("name".into(), Value::Str(name)),
                    ("city".into(), Value::Str(city)),
                ])
                .unwrap();
                prepare(&schema, &Value::Map(value)).unwrap()
            })
            .collect();
        let mut index = SearchIndex::new(schema, 5_000, None).unwrap();
        index.add(records).unwrap();
        let removed: Vec<_> = (0..5_000).step_by(9).map(RecordId::Int).collect();
        index.remove(&removed).unwrap();
        index
    }

    /// The report of queries that search the index one by one: its pairs in
    /// slot order, candidates and truncation.
    fn one_by_one(
        index: &SearchIndex,
        options: SearchOptions,
    ) -> (Vec<(usize, usize)>, usize, bool) {
        let (mut pairs, mut candidates, mut truncated) = (Vec::new(), 0, false);
        for left in index.store().active_slots() {
            let result = index
                .visit_pairs(left, options, false, &[], None, &mut |right, _| {
                    pairs.push((left, right));
                    Ok(())
                })
                .unwrap();
            candidates += result.candidates;
            truncated |= result.truncated;
        }
        (pairs, candidates, truncated)
    }

    fn pairs(report: &PairReport) -> Vec<(usize, usize)> {
        let mut pairs: Vec<_> = report.matches.iter().map(|m| (m.left, m.right)).collect();
        pairs.sort_unstable();
        pairs
    }

    #[test]
    fn joined_reports_equal_searches_one_by_one() {
        let index = index();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let min_score = 0.75;
        let mut options = SearchOptions {
            min_score,
            limit: usize::MAX,
            max_entries: usize::MAX,
        };
        let joins = index.lexical_joins(min_score, false);
        assert!(joins.len() == 2 && joins.iter().all(Option::is_some));
        let expected = one_by_one(&index, options);
        assert!(expected.0.len() > 20, "{}", expected.0.len());
        let find = |options| index.find(options, false, usize::MAX, usize::MAX).unwrap();
        for report in [find(options), pool.install(|| find(options))] {
            assert_eq!(pairs(&report), expected.0);
            assert_eq!(report.candidates, expected.1);
            assert!(!report.candidate_truncated);
        }

        // A work limit loses no pair the index would have found.
        options.max_entries = 400;
        let limited = one_by_one(&index, options);
        assert!(limited.2);
        let report = find(options);
        let found = pairs(&report);
        assert!(
            limited
                .0
                .iter()
                .all(|pair| found.binary_search(pair).is_ok())
        );
        assert!(report.candidate_truncated || found == expected.0);

        let groups = index
            .groups(GroupOptions {
                min_score,
                max_entries: usize::MAX,
                exhaustive: false,
                max_group_size: 100,
                max_pairs: usize::MAX,
                max_exhaustive_pairs: usize::MAX,
                max_semantic_comparisons: usize::MAX,
            })
            .unwrap();
        assert_eq!(groups.qualifying_pairs, expected.0.len());
        assert!(index.lexical_joins(0.8, true).is_empty());
    }
}
