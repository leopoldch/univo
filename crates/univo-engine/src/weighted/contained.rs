//! The texts of a field whose words another one holds
//! ([`univo_core::held_words`]), which learned weights take for a partial
//! likeness. The bounds and joins of the lexical index do not know them, as
//! they do not know acronyms: they are listed here, and every search from a
//! partial likeness reads them too.
//!
//! A text that many records hold is left out: that both of two persons are
//! called "Mary", one "Mary Barrie", says no more than any common value.
//!
//! Nothing is compared: a text that another one holds has the hash of one of
//! its runs of words. The cost follows the words of the field, not its pairs.

use univo_core::{
    FieldKind, FieldState, PreparedRecord, TextMode, partition_fingerprint, word_runs,
    word_sequence,
};

use crate::SearchIndex;

/// Records one task reads.
const TASK: usize = 4_096;
/// Set in the hash of a text of several words, which may hold others.
const SEVERAL: u64 = 1;
/// Records that hold the words of a text at most, itself or in a longer one,
/// for them to say something. Chosen on validation data, where anything from
/// 12 to 40 does as well: see `docs/design/search.md`.
const MOST_HOLDING: usize = 20;
/// Bits of a [`Filter`] for each hash.
const SPARSE: usize = 32;

/// The active records of one field whose text holds another one, or is held.
#[derive(Default)]
pub(crate) struct Contained {
    /// One bit for each slot; empty when there is none.
    held: Vec<u64>,
    /// The texts that others hold, by the hash of their words.
    short: Lists,
    /// Those that hold them, by the hash of the run they share.
    long: Lists,
}

/// Slots by hash, in order.
#[derive(Default)]
struct Lists {
    hashes: Vec<u64>,
    slots: Vec<u32>,
}

impl Lists {
    fn new(entries: Vec<(u64, u32)>) -> Self {
        let (hashes, slots) = entries.into_iter().unzip();
        Self { hashes, slots }
    }

    fn of(&self, hash: u64) -> &[u32] {
        let start = self.hashes.partition_point(|&other| other < hash);
        let count = self.hashes[start..].partition_point(|&other| other == hash);
        &self.slots[start..start + count]
    }
}

/// Tells most hashes that are not of a set.
struct Filter(Vec<u64>);

impl Filter {
    fn new(count: usize, hashes: impl Iterator<Item = u64>) -> Self {
        let words = (count * SPARSE / 64).next_power_of_two();
        let mut filter = Self(vec![0; words]);
        for hash in hashes {
            let (word, bit) = filter.place(hash);
            filter.0[word] |= bit;
        }
        filter
    }

    #[allow(clippy::cast_possible_truncation)] // Only some bits are read.
    fn place(&self, hash: u64) -> (usize, u64) {
        let mixed = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let word = (mixed >> 32) as usize & (self.0.len() - 1);
        (word, 1 << (mixed >> 26 & 63))
    }

    fn may_hold(&self, hash: u64) -> bool {
        let (word, bit) = self.place(hash);
        self.0[word] & bit != 0
    }
}

/// The text of `field`, unless its mode compares it another way.
fn text<'a>(index: &SearchIndex, record: &'a PreparedRecord, field: usize) -> Option<&'a str> {
    let lexical = matches!(
        &index.schema().fields()[field].kind,
        FieldKind::Text(text) if matches!(text.mode, TextMode::Lexical | TextMode::Hybrid)
    );
    match &record.fields()[field].state {
        FieldState::Text(text) if lexical => Some(text),
        _ => None,
    }
}

/// The hash of a run of words in one partition, without [`SEVERAL`]: records
/// of two partitions are never compared, so neither says how common a text is
/// in the other.
fn key(hash: u64, partition: u64) -> u64 {
    // Neither 0, which is no text, nor SEVERAL alone.
    (hash.wrapping_add(partition) & !SEVERAL).max(2)
}

/// What the partition of `record` adds to its hashes: nothing without any.
fn partition(record: &PreparedRecord) -> u64 {
    if record.partition().is_empty() {
        return 0;
    }
    partition_fingerprint(record).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

impl Contained {
    /// Those of each field: none for one that is no lexical or hybrid text.
    /// The fields of a record are read together, being next to each other.
    #[allow(clippy::cast_possible_truncation)] // Slots.
    pub(super) fn all(index: &SearchIndex) -> Vec<Self> {
        let store = index.store();
        let records = store.records();
        let fields = index.schema().fields().len();
        let tasks = records.len().div_ceil(TASK);
        let slots = |task: usize| task * TASK..((task + 1) * TASK).min(records.len());
        // By record, then by field; 0 for what neither holds nor is held.
        let whole = crate::in_parallel(tasks, |task| {
            let mut part = Vec::with_capacity(TASK * fields);
            for slot in slots(task) {
                let partition = partition(&records[slot]);
                for field in 0..fields {
                    let text = text(index, &records[slot], field).filter(|_| store.is_active(slot));
                    let words = text.map(word_sequence);
                    part.push(words.map_or(0, |words| {
                        words.hash.map_or(0, |hash| key(hash, partition))
                            | if words.several { SEVERAL } else { 0 }
                    }));
                }
            }
            part
        });
        let of = |field: usize| {
            let parts = whole.iter().flat_map(move |part| part.chunks_exact(fields));
            parts.map(move |row| row[field])
        };
        let known = crate::in_parallel(fields, |field| {
            // Without a text of several words, none holds another.
            of(field).any(|hash| hash & SEVERAL != 0).then(|| {
                let texts = of(field)
                    .map(|hash| hash & !SEVERAL)
                    .filter(|&hash| hash != 0);
                Filter::new(records.len(), texts)
            })
        });
        let runs = crate::in_parallel(tasks, |task| {
            let mut found: Vec<Vec<(u64, u32)>> = vec![Vec::new(); fields];
            for (slot, row) in slots(task).zip(whole[task].chunks_exact(fields)) {
                let partition = partition(&records[slot]);
                for (field, _) in row
                    .iter()
                    .enumerate()
                    .filter(|(_, hash)| *hash & SEVERAL != 0)
                {
                    if let (Some(text), Some(known)) =
                        (text(index, &records[slot], field), &known[field])
                    {
                        word_runs(text, |run| {
                            let run = key(run, partition);
                            if known.may_hold(run) {
                                found[field].push((run, slot as u32));
                            }
                        });
                    }
                }
            }
            found
        });
        drop(known);
        crate::in_parallel(fields, |field| {
            let long = runs
                .iter()
                .flat_map(|found| &found[field])
                .copied()
                .collect();
            Self::new(records.len(), of(field).map(|hash| hash & !SEVERAL), long)
        })
    }

    /// `texts` holds the hash of the text at each slot, or 0, and `long` the
    /// runs that may be one of them, with the slots of the texts they are in.
    #[allow(clippy::cast_possible_truncation)] // Slots.
    fn new(len: usize, texts: impl Iterator<Item = u64>, mut long: Vec<(u64, u32)>) -> Self {
        if long.is_empty() {
            return Self::default();
        }
        long.sort_unstable();
        // A run may come back in a text.
        long.dedup();
        let wanted = Filter::new(long.len(), long.iter().map(|&(run, _)| run));
        let is_run = |hash: u64| long.binary_search_by_key(&hash, |&(run, _)| run).is_ok();
        let mut short: Vec<(u64, u32)> = texts
            .zip(0..)
            .filter(|&(hash, _)| hash != 0 && wanted.may_hold(hash) && is_run(hash))
            .collect();
        short.sort_unstable();
        // The filter let some runs through that are no text, and some are in
        // too many records.
        let count = |list: &[(u64, u32)], hash: u64| {
            let start = list.partition_point(|&(other, _)| other < hash);
            let rest = list[start..].iter();
            let same = rest.take_while(|&&(other, _)| other == hash);
            same.take(MOST_HOLDING + 1).count()
        };
        let mut kept: Vec<u64> = short.iter().map(|&(hash, _)| hash).collect();
        kept.dedup();
        kept.retain(|&hash| count(&short, hash) + count(&long, hash) <= MOST_HOLDING);
        for list in [&mut short, &mut long] {
            list.retain(|(hash, _)| kept.binary_search(hash).is_ok());
        }
        if long.is_empty() {
            return Self::default();
        }
        let mut held = vec![0u64; len.div_ceil(64)];
        for &(_, slot) in long.iter().chain(&short) {
            held[slot as usize / 64] |= 1 << (slot % 64);
        }
        Self {
            held,
            short: Lists::new(short),
            long: Lists::new(long),
        }
    }

    /// Whether the text at `slot` holds another one, or is held.
    pub(super) fn holds(&self, slot: usize) -> bool {
        let word = self.held.get(slot / 64);
        word.is_some_and(|word| word >> (slot % 64) & 1 == 1)
    }

    /// Whether the words of one of two texts of `field`, in one partition, are
    /// held by the other, and by few records.
    pub(super) fn between(
        &self,
        index: &SearchIndex,
        field: usize,
        (left, right): (usize, usize),
    ) -> bool {
        if !(self.holds(left) && self.holds(right)) {
            return false;
        }
        let records = index.store().records();
        let [a, b] = [left, right].map(|slot| text(index, &records[slot], field));
        // Of a text too common to be listed, the runs are as common: it holds none
        // that is, and no record of it is marked.
        a.zip(b)
            .is_some_and(|(a, b)| univo_core::held_words(a, b).is_some())
    }

    /// The slots of the texts that hold the one at `slot`, then of those it
    /// holds, in its partition.
    pub(crate) fn lists<'a>(
        &'a self,
        index: &SearchIndex,
        (slot, field): (usize, usize),
    ) -> Vec<&'a [u32]> {
        if !self.holds(slot) {
            return Vec::new();
        }
        let record = &index.store().records()[slot];
        let Some(text) = text(index, record, field) else {
            return Vec::new();
        };
        let partition = partition(record);
        let mut lists = vec![
            word_sequence(text)
                .hash
                .map_or(&[][..], |hash| self.long.of(key(hash, partition))),
        ];
        word_runs(text, |run| lists.push(self.short.of(key(run, partition))));
        lists.retain(|list| !list.is_empty());
        lists
    }
}

impl SearchIndex {
    /// The texts of each field that others hold, by schema index, since the
    /// records changed: none for a field where learning the weights
    /// ([`Self::fit_weights`]), which comes first, found that they say nothing.
    pub(crate) fn contained(&self) -> &[Contained] {
        self.contained.get_or_init(|| Contained::all(self))
    }

    /// Whether the words of one text of `field` are held by the other, and by few
    /// records.
    pub(super) fn contains(&self, field: usize, left: usize, right: usize) -> bool {
        self.contained()[field].between(self, field, (left, right))
    }
}

#[cfg(test)]
mod tests {
    use univo_core::{
        FieldPath, Map, RecordId, Schema, Text, TextMode, Value, held_words, prepare,
    };

    use super::*;

    fn index() -> SearchIndex {
        let path = |name: &str| FieldPath::parse(name).unwrap();
        let edit = Text {
            mode: TextMode::Edit,
            ..Text::default()
        };
        let schema = Schema::builder()
            .id_field(path("id"))
            .text(path("name"), Text::default())
            .text(path("edit"), edit)
            .build()
            .unwrap();
        SearchIndex::new(schema, 1_000, None).unwrap()
    }

    fn add(index: &mut SearchIndex, names: &[String]) {
        let first = index.len();
        let records = names.iter().zip(first..).map(|(name, id)| {
            let text = || Value::Str(name.clone());
            let id = Value::Int(i64::try_from(id).unwrap());
            let entries = vec![
                ("id".into(), id),
                ("name".into(), text()),
                ("edit".into(), text()),
            ];
            prepare(index.schema(), &Value::Map(Map::new(entries).unwrap())).unwrap()
        });
        let records = records.collect();
        index.add(records).unwrap();
    }

    /// What each slot is listed with is what its words say, and no more than
    /// the active records.
    fn check(index: &SearchIndex, names: &[String]) -> usize {
        let store = index.store();
        let mut pairs = 0;
        for slot in store.active_slots() {
            let lists = index.contained()[0].lists(index, (slot, 0));
            let mut found: Vec<u32> = lists.into_iter().flatten().copied().collect();
            found.sort_unstable();
            found.dedup();
            let holds = |&other: &usize| {
                let hash = held_words(&names[slot], &names[other]);
                let said = hash.is_some_and(|hash| {
                    let holding = store.active_slots().filter(|&slot| {
                        let mut found = word_sequence(&names[slot]).hash == Some(hash);
                        word_runs(&names[slot], |run| found |= run == hash);
                        found
                    });
                    holding.count() <= MOST_HOLDING
                });
                assert_eq!(index.contains(0, slot, other), said);
                said
            };
            let expected: Vec<usize> = store.active_slots().filter(holds).collect();
            let found: Vec<usize> = found.into_iter().map(|other| other as usize).collect();
            assert_eq!(found, expected, "{}", names[slot]);
            assert_eq!(index.contained()[0].holds(slot), !expected.is_empty());
            assert!(!index.contained()[1].holds(slot));
            let lane = univo_core::PARTIAL_SIMILARITY;
            let proposed = index
                .proposed(slot, lane, usize::MAX, false, &[], index.contained())
                .unwrap();
            assert!(expected.iter().all(|other| proposed.contains(other)));
            pairs += expected.len();
        }
        pairs
    }

    #[test]
    fn the_texts_listed_are_those_the_words_say_as_records_come_and_go() {
        // The first words are in most names, the last ones in few.
        let mut draws = crate::search::Draws::new(7);
        let mut name = |_| {
            let count = 1 + draws.below(4);
            let words = (0..count).map(|_| {
                let known = [4, 12, 60][draws.below(3)];
                match draws.below(known) {
                    0 => "of".to_owned(),
                    1 => "12".to_owned(),
                    word => format!("lyon{word}"),
                }
            });
            words.collect::<Vec<_>>().join(" ")
        };
        let mut names: Vec<String> = (0..300).map(&mut name).collect();
        // As many records as say something, and one more.
        for (word, count) in [("quay", MOST_HOLDING), ("dock", MOST_HOLDING + 1)] {
            let either =
                |number: usize| [word.to_owned(), format!("old {word}")][number % 2].clone();
            names.extend((0..count).map(either));
        }
        let mut index = index();
        add(&mut index, &names);
        let before = check(&index, &names);
        // As many words as are read, and one more.
        let mut long = (0..16).map(|word| format!("w{word}")).collect::<Vec<_>>();
        let mut added = vec!["w3 w4".to_owned(), long.join(" ")];
        long.push("w16".into());
        added.extend([long.join(" "), "north of lyon".into()]);
        add(&mut index, &added);
        names.extend(added);
        let after = check(&index, &names);
        // "w3 w4" and the text of 16 words, each from the other.
        assert_eq!(after, before + 2);
        assert!(before > 200, "{before}");
        // Some are left out, being common.
        let every = names.iter().flat_map(|a| names.iter().map(move |b| (a, b)));
        let every = every.filter(|(a, b)| held_words(a, b).is_some()).count();
        assert!(every > 2 * after, "{every} {after}");
        let removed: Vec<RecordId> = (0..340).step_by(3).map(RecordId::Int).collect();
        index.remove(&removed).unwrap();
        assert!(check(&index, &names) < after);
    }
}
