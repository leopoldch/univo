//! The pairs of a report by learned weights, found by the values records
//! share instead of by a search for each record.
//!
//! A pair needs a number of bits, and each level of each field gives at most
//! so many. Every record therefore chooses which levels of which fields to
//! read, its *lanes*: all it leaves out must add up to less than a pair
//! needs, so that a pair that reaches it agrees on a lane. Among the choices
//! that hold, a record takes the one expected to read the fewest others
//! ([`Report::choose`]): equal postcodes and close surnames, say, rather than
//! equal cities.
//!
//! Two fields that differ take bits away, so a pair that agrees only on what
//! was left out weighs less than those levels when both records hold the
//! fields that were read. A record therefore chooses once for each *class* of
//! others, those that hold the same fields ([`Classes`]). A pair is found from
//! the record whose fields are the less common, so that only those few read
//! the lanes that unusual records ask for.
//!
//! - **Equal values** are read from the records of each value.
//! - **Close and partial likenesses** depend on the two values only: each
//!   field is joined once over its distinct values, whatever the number of
//!   records that hold them, then the records of two alike values are
//!   paired.
//!
//! Most pairs so proposed share one value and nothing else. The values alike
//! each one are found before any record is compared and kept ([`Alike`]): a
//! record then marks those alike its own, and reads the level of a field from
//! the number of the other value ([`Marks`]). Where they are not kept, the
//! sizes and signatures of the texts bound that level. A pair that an earlier
//! lane also reads is left to it. Only the pairs that may still reach the
//! minimum are compared.
//! The bounds never reject a pair that reaches it, and the weight that
//! decides is the one every other path computes: the report is the same.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use rustc_hash::FxBuildHasher;
use univo_core::{
    CLOSE_SIMILARITY, CompactTexts, FieldKind, Level, NormalizedValue, PARTIAL_SIMILARITY, Result,
    StateView, TextMode, ValueView, field_similarity, has_value, partition_fingerprint,
};

use super::{Kept, Ranked, Scale, WeightedOptions};
use crate::SearchIndex;
use crate::lexical::join::LexicalJoin;
use crate::lexical::{BATCH, TextBlock};
use crate::order::{sort_by_numbers, sort_few};
use crate::search::lane_threshold;

mod both;

use both::Through;

/// The number of a missing value.
const NONE: u32 = u32::MAX;
/// Set in the number of a value whose text has initials: it may be alike an
/// acronym, which the bounds on its letters do not know.
const INITIALS: u32 = 1 << 31;
/// Set in the number of a value that holds the words of another one, or whose
/// words are held: two such values may be partly alike, which the bounds on
/// their letters do not know either.
const WITHIN: u32 = 1 << 30;
/// The number of a value, without what is set in it.
const VALUE: u32 = !(INITIALS | WITHIN);
/// Bits added to every bound against rounding.
const SLACK: f32 = 1e-3;
/// Amounts of bits left out among which the cheapest choice of each is kept.
const STEPS: usize = 64;
/// Values joined, and searched in that join, to estimate what searching the
/// join of a field costs.
const SAMPLED: usize = 16_384;
const SEARCHED: usize = 256;
/// Cost of reading an entry of a join, building it included, a pair of a list
/// of equal values being 1. From 1.5 to 6, times do not change.
const ENTRY_COST: f32 = 3.0;
/// What an entry of the join from a partial likeness costs, one of the join
/// from a close one being 1: more of what it finds is to be compared, and it is
/// often built for a few values.
const PARTIAL_COST: f32 = 4.0;
/// Records, or values, one task reads.
const TASK: usize = 256;
/// Pairs of alike values kept for each record, at most: 8 bytes each.
const MOST_ALIKE: usize = 16;
/// Entries read for each record, at most, to know all the values alike each
/// one in a field where fewer are asked for.
const COMPLETED: f32 = 16.0;

/// A join searched for fewer than one in so many of its values holds only what
/// those look up.
const FEW_ASK: usize = 4;

const EQUAL: u8 = 1 << Level::Equal as u8;
const CLOSE: u8 = 1 << Level::Close as u8;
const PARTIAL: u8 = 1 << Level::Partial as u8;

/// Cost of a pair of records with alike values, whose lists are short and
/// each in its own place in memory, a pair of a list of equal values being 1.
const ALIKE_COST: f32 = 12.0;
/// Records for each value, at least, for its texts to be bounded from a table
/// by value.
const SHARED: usize = 4;
/// Records from which a list is compared by batches.
const SHORT: usize = 8;
/// Records of a value from which the short lists of those alike it are
/// gathered, each up to this many records too: each costs a read elsewhere in
/// memory, once instead of once for each record.
const GATHERED: usize = 16;
/// Records compared with each record of a task before the next ones: they
/// stay in the cache.
const PART: usize = 2_048;
/// Set in the number of a value partly alike another, in [`Alike`].
const PARTLY: u32 = 1 << 31;
/// Set in the first value of a pair that each of the two is to know.
const BOTH: u32 = 1 << 31;

/// What a record knows of a value of a field, in [`Marks`]: nothing, that it
/// is equal, close or partly alike its own, or that there is none.
const UNKNOWN: u8 = 0;
const SAME: u8 = 1;
const NEAR: u8 = 2;
const PARTLY_NEAR: u8 = 3;
const MISSING: u8 = 4;
/// Classes of records at most.
const CLASSES: usize = 16;

/// The records by the fields they hold a value in.
struct Classes {
    /// The class of each slot.
    of: Vec<u8>,
    /// The fields every record of each class holds, one bit each. Fields from
    /// the 65th on are never listed, which only reads more.
    held: Vec<u64>,
    /// The share of the records in each class.
    shares: Vec<f32>,
}

/// What [`Report::may_reach_block`] reads of every record, field by field, in
/// the order of the lists of one field: a list is then read in order, not
/// from a place in memory for each of its records.
#[derive(Default)]
struct Block {
    /// The number of a missing value is that of the values of the field.
    numbers: Vec<Vec<u32>>,
    /// Of the fields whose alike values are not all known, and whose texts
    /// are not in [`Report::shared`].
    texts: Vec<Option<TextBlock>>,
}

/// The values alike each value of one field, found before any pair of records
/// is compared.
#[derive(Default)]
struct Alike {
    /// Where the values alike each one start in `values`, and the end; empty
    /// when none are kept.
    starts: Vec<u32>,
    /// Numbers, with [`PARTLY`].
    values: Vec<u32>,
    /// The lowest level from which each value knows all those alike it.
    known: Vec<Option<Level>>,
    /// Whether every value knows all those alike it.
    complete: bool,
}

impl Alike {
    /// The values alike `value`, with their level.
    fn of(&self, value: usize) -> impl Iterator<Item = (u32, Level)> + '_ {
        let places = match self.starts.get(value..value + 2) {
            Some(ends) => ends[0] as usize..ends[1] as usize,
            None => 0..0,
        };
        self.values[places].iter().map(|&other| {
            let partly = other & PARTLY != 0;
            let level = if partly { Level::Partial } else { Level::Close };
            (other & !PARTLY, level)
        })
    }

    /// How many values are kept for `value`.
    fn count(&self, value: usize) -> usize {
        let ends = self.starts.get(value..value + 2);
        ends.map_or(0, |ends| (ends[1] - ends[0]) as usize)
    }

    /// `pairs` in order of their first value, and of the other one too for
    /// those marked [`BOTH`].
    fn new(values: usize, pairs: Vec<Vec<(u32, u32)>>, known: Vec<Option<Level>>) -> Self {
        let mut starts = vec![0u32; values + 1];
        let back = |value: u32, other: u32| (value & BOTH != 0).then_some(other & !PARTLY);
        for &(value, other) in pairs.iter().flatten() {
            starts[(value & !BOTH) as usize + 1] += 1;
            if let Some(other) = back(value, other) {
                starts[other as usize + 1] += 1;
            }
        }
        for value in 0..values {
            starts[value + 1] += starts[value];
        }
        let mut next = starts.clone();
        let mut found = vec![0; starts[values] as usize];
        let mut put = |value: u32, other: u32| {
            let place = &mut next[value as usize];
            found[*place as usize] = other;
            *place += 1;
        };
        for (value, other) in pairs.into_iter().flatten() {
            let known = value & !BOTH;
            put(known, other);
            if let Some(told) = back(value, other) {
                put(told, known | other & PARTLY);
            }
        }
        let complete = known.iter().all(|&known| known == Some(Level::Partial));
        Self {
            starts,
            values: found,
            known,
            complete,
        }
    }
}

/// The values of a field that are to know those alike them.
struct Searched {
    /// From which level each value does.
    asked: Vec<Option<Level>>,
    /// Those searched for from a partial likeness, then from a close one.
    queries: [Vec<u32>; 2],
    /// Whether every value is searched for, then: each finds the later ones
    /// only, for both.
    once: [bool; 2],
}

impl Searched {
    fn new(asked: Vec<Option<Level>>) -> Self {
        let count = |level| asked.iter().filter(|&&from| from == Some(level)).count();
        let levels = [Level::Partial, Level::Close];
        let once = levels.map(|level| count(level) > asked.len() / 2);
        #[allow(clippy::cast_possible_truncation)] // Fewer values than slots.
        let numbered = || (0..asked.len() as u32).zip(&asked);
        let queries = [0, 1].map(|at| {
            let queries = numbered().filter(|&(_, &from)| once[at] || from == Some(levels[at]));
            queries.map(|(value, _)| value).collect()
        });
        Self {
            asked,
            queries,
            once,
        }
    }

    /// Whether `value` is to know those that the searches from `level` find.
    fn asks(&self, value: u32, level: Level) -> bool {
        self.asked[value as usize] == Some(level)
    }
}

/// How the value of one record compares with every value of each field, for
/// one thread. All [`UNKNOWN`] between two records.
struct Marks {
    codes: Vec<Vec<u8>>,
}

/// How a record bounds one field of the others.
#[derive(Clone, Copy)]
struct Bound {
    field: usize,
    number: u32,
    /// The lowest level from which the values alike are all known.
    known: Option<Level>,
    /// Whether the marks hold the values alike; otherwise only an equal one
    /// is told from the others.
    marked: bool,
    /// The most the field adds to a pair of this lane, by what is known of
    /// the other value.
    bits: [f32; 5],
    highest: f32,
    /// The most an unknown value adds when its text cannot be close, then
    /// not even partly alike.
    unlike: [f32; 2],
}

/// The records of several short lists, and what they are compared by.
#[derive(Default)]
struct Gathered {
    /// The level of each, 8 bits, then its class, 8 bits, and its slot.
    records: Vec<u64>,
    slots: Vec<u32>,
    block: Block,
    lists: Vec<List>,
}

/// What a thread writes while it reads the lists of a field.
struct Desk {
    marks: Marks,
    lists: Vec<List>,
    gathered: Gathered,
}

/// The bits of a level that an earlier lane reads: the pair is its own.
const ELSEWHERE: f32 = -1e4;

/// Records at places of the lists of a field, all of one class, that a value
/// proposes at a level.
#[derive(Clone)]
struct List {
    level: Level,
    class: usize,
    places: Range<usize>,
}

/// A value as the choice of lanes sees it. Records whose values look the same
/// share a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Look {
    held: bool,
    /// Bits an equal value adds, rounded up. In the last look of a plan, which
    /// is that of the partition, the class of the record, and `held` tells
    /// whether it finds those of its own class: not in the second of two linked
    /// sources.
    equal: i16,
    /// Records that hold the value, as a power of two.
    records: u8,
}

/// The number of each plan.
type Numbered = HashMap<Box<[Look]>, u32, FxBuildHasher>;

/// The numbers of the plans of some records, and those plans.
type Planned = (Vec<u32>, Vec<Box<[Look]>>);

impl Classes {
    /// The most common sets of fields get a class each, and the others share
    /// the last one.
    fn new(numbers: &[u32], fields: usize) -> Self {
        let held = |numbers: &[u32]| {
            let bits = numbers.iter().take(64).enumerate();
            bits.fold(0u64, |held, (field, &number)| {
                held | u64::from(number != NONE) << field
            })
        };
        let slots = numbers.len() / fields;
        let of_slot = |slot: usize| held(&numbers[slot * fields..(slot + 1) * fields]);
        let count = |range: Range<usize>| {
            let mut counts = BTreeMap::<u64, usize>::new();
            for slot in range {
                *counts.entry(of_slot(slot)).or_default() += 1;
            }
            counts.into_iter().collect()
        };
        let mut counts = BTreeMap::<u64, usize>::new();
        for (set, count) in collect(slots, count) {
            *counts.entry(set).or_default() += count;
        }
        let mut sets: Vec<(usize, u64)> = counts.into_iter().map(|(set, n)| (n, set)).collect();
        sort_by_numbers(&mut sets, |&(count, set)| (!(count as u64), !set));
        let mut classes: Vec<u64> = sets.iter().take(CLASSES).map(|&(_, set)| set).collect();
        if let Some(last) = classes.get_mut(CLASSES - 1) {
            *last = sets[CLASSES - 1..]
                .iter()
                .fold(!0, |all, (_, set)| all & set);
        }
        if classes.is_empty() {
            classes.push(0);
        }
        let own = &classes[..classes.len().min(CLASSES - 1)];
        let class = |slot: usize| {
            let set = of_slot(slot);
            let class = own.iter().position(|&other| other == set);
            #[allow(clippy::cast_possible_truncation)] // At most CLASSES.
            let class = class.unwrap_or(classes.len() - 1) as u8;
            class
        };
        let of = collect(slots, |range| range.map(class).collect());
        let mut sizes = vec![0usize; classes.len()];
        for &class in &of {
            sizes[usize::from(class)] += 1;
        }
        let share = |size| single_count(size) / single_count(of.len().max(1));
        Self {
            shares: sizes.into_iter().map(share).collect(),
            of,
            held: classes,
        }
    }

    /// The places of `slots`, which are in order of class there, for each
    /// class.
    fn split<'a>(
        &'a self,
        slots: &'a [u32],
        mut places: Range<usize>,
    ) -> impl Iterator<Item = (usize, Range<usize>)> {
        std::iter::from_fn(move || {
            let rest = &slots[places.clone()];
            let class = self.of[*rest.first()? as usize];
            let held = rest.partition_point(|&slot| self.of[slot as usize] == class);
            let found = places.start..places.start + held;
            places.start = found.end;
            Some((usize::from(class), found))
        })
    }
}

/// The records of each distinct value of one field, partition by partition.
struct Values {
    /// Where the records of each value start in `slots`, and the end.
    starts: Vec<u32>,
    /// Active slots by value, then by class, in order.
    slots: Vec<u32>,
    /// The bits an equal value adds, by value.
    equal: Vec<f32>,
    /// The first value of each partition, in order.
    partitions: Vec<u32>,
}

impl Values {
    /// The values of `field`, with the number of each record's in `numbers`,
    /// where the fields of a record follow each other.
    fn new((index, scale): (&SearchIndex, &Scale), field: usize, numbers: &[AtomicU32]) -> Self {
        use rayon::prelude::*;
        let fields = index.schema().fields().len();
        let described = &index.schema().fields()[field];
        let store = index.store();
        let contained = &index.contained()[field];
        let mut keyed: Vec<(u64, u64, u32)> = collect(store.len(), |range| {
            range
                .filter(|&slot| index.store().is_active(slot))
                .filter_map(|slot| {
                    let prepared = store.record(slot).field(field);
                    let key = has_value(described, &prepared)
                        .then(|| prepared.value_key())
                        .flatten()?;
                    // Slots are below 2^30, checked by the caller.
                    #[allow(clippy::cast_possible_truncation)]
                    Some((partition_fingerprint(store.record(slot)), key, slot as u32))
                })
                .collect()
        });
        if rayon::current_thread_index().is_some() {
            keyed.par_sort_unstable();
        } else {
            keyed.sort_unstable();
        }
        let (mut starts, mut partitions) = (Vec::new(), Vec::new());
        let mut last = None;
        // Fewer values than slots.
        #[allow(clippy::cast_possible_truncation)]
        for (place, &(partition, key, _)) in keyed.iter().enumerate() {
            if last != Some((partition, key)) {
                if last.is_none_or(|(before, _)| before != partition) {
                    partitions.push(starts.len() as u32);
                }
                last = Some((partition, key));
                starts.push(place as u32);
            }
        }
        let count = starts.len();
        #[allow(clippy::cast_possible_truncation)]
        starts.push(keyed.len() as u32);
        let equal = collect(count, |range| {
            let number = |value: usize| {
                let places = starts[value] as usize..starts[value + 1] as usize;
                let first = keyed[places.start].2 as usize;
                for &(_, _, slot) in &keyed[places] {
                    let slot = slot as usize;
                    let keys = store.record(slot).field(field).acronym_keys();
                    let initials = if keys.initials == [0; 2] { 0 } else { INITIALS };
                    let within = if contained.holds(slot) { WITHIN } else { 0 };
                    #[allow(clippy::cast_possible_truncation)] // Fewer values than slots.
                    let number = value as u32 | initials | within;
                    numbers[slot * fields + field].store(number, Ordering::Relaxed);
                }
                let share = scale.common(field, first).map(|(_, share)| share);
                single(scale.weights.fields[field].weight(Level::Equal, share))
            };
            range.map(number).collect()
        });
        Self {
            starts,
            slots: keyed.into_iter().map(|(_, _, slot)| slot).collect(),
            equal,
            partitions,
        }
    }

    /// The values of the partition of `value`.
    fn partition(&self, value: u32) -> Range<u32> {
        let after = self.partitions.partition_point(|&first| first <= value);
        let end = self.partitions.get(after).copied();
        self.partitions[after - 1]..end.unwrap_or(u32::MAX)
    }

    fn len(&self) -> usize {
        self.equal.len()
    }

    /// Where the records of a value are in `slots`.
    fn places(&self, value: usize) -> Range<usize> {
        self.starts[value] as usize..self.starts[value + 1] as usize
    }

    fn records(&self, value: usize) -> &[u32] {
        &self.slots[self.places(value)]
    }

    /// Orders the records of each value by class.
    fn by_class(&mut self, classes: &Classes) {
        // Pairs of numbers, sorted by the code that others use: a wheel is light.
        let mut keyed: Vec<(u32, u32)> = Vec::new();
        let mut rest = self.slots.as_mut_slice();
        let sizes = self.starts.windows(2).map(|ends| ends[1] - ends[0]);
        for size in sizes {
            let (records, after) = std::mem::take(&mut rest).split_at_mut(size as usize);
            if records.len() < 2 {
                rest = after;
                continue;
            }
            keyed.clear();
            keyed.extend(
                records
                    .iter()
                    .map(|&slot| (u32::from(classes.of[slot as usize]), slot)),
            );
            keyed.sort_unstable();
            for (record, &(_, slot)) in records.iter_mut().zip(&keyed) {
                *record = slot;
            }
            rest = after;
        }
    }

    /// The record that stands for a value.
    fn first(&self, value: usize) -> usize {
        self.slots[self.starts[value] as usize] as usize
    }
}

/// What a report reads, for a number of bits a pair needs.
struct Report<'a> {
    index: &'a SearchIndex,
    scale: &'a Scale,
    options: WeightedOptions,
    needed: f32,
    fields: usize,
    values: Vec<Values>,
    /// The number of each field's value by record, [`NONE`] without one.
    numbers: Vec<u32>,
    classes: Classes,
    /// The plan of each record, by number.
    plans: Vec<u32>,
    /// The levels a plan reads of each field, against each class.
    lanes: Vec<u8>,
    /// Bits of the levels of each field.
    bits: Vec<[f32; 4]>,
    /// For each field, the position of its lexical index, if it is a text.
    lexical: Vec<Option<usize>>,
    /// The values of each field by number; none for a field that is no text.
    texts: Vec<CompactTexts>,
    /// What bounds the texts of each field where many records share one, by
    /// number: few enough to be read from there for each of a list.
    shared: Vec<Option<TextBlock>>,
    /// Fields in the order the bounds of a block read them: those whose
    /// difference takes the most away first.
    order: Vec<usize>,
    /// The rank of each field among the lanes: a pair belongs to the first
    /// that proposes it, those of the shortest lists first.
    ranks: Vec<usize>,
    /// What finding the values alike one costs, for each field: from a
    /// partial likeness, and from a close one.
    searches: Vec<[f32; 2]>,
    alike: Vec<Alike>,
    through: Through,
}

/// Runs `make` over ranges of [`TASK`] that cover `0..len`, in parallel
/// inside a Rayon pool, and joins the results in order.
fn collect<T: Send>(len: usize, make: impl Fn(Range<usize>) -> Vec<T> + Sync + Send) -> Vec<T> {
    if rayon::current_thread_index().is_none() {
        return make(0..len);
    }
    let parts = crate::in_parallel(len.div_ceil(TASK * 16), |task| {
        make(task * TASK * 16..((task + 1) * TASK * 16).min(len))
    });
    let mut all = Vec::with_capacity(parts.iter().map(Vec::len).sum());
    for part in parts {
        all.extend(part);
    }
    all
}

#[allow(clippy::cast_possible_truncation)]
fn single(bits: f64) -> f32 {
    bits as f32
}

impl SearchIndex {
    /// The pairs of a report by values, or `None` when it cannot be read
    /// that way: a semantic field, an object, whose likeness is not that of
    /// one value, a work limit, which counts the entries of a search, or a
    /// minimum so low that a pair that agrees on no field reaches it.
    pub(super) fn pairs_by_value(
        &self,
        scale: &Scale,
        needed: f64,
        options: WeightedOptions,
    ) -> Result<Option<Kept>> {
        let unlimited = options.max_entries >= u32::MAX as usize;
        if options.every_lane || !unlimited || self.store().len() >= WITHIN as usize {
            return Ok(None);
        }
        let schema = self.schema().fields();
        let semantic = |kind: &FieldKind| matches!(kind, FieldKind::Text(text) if text.mode == TextMode::Semantic);
        if schema.iter().any(|field| semantic(&field.kind)) {
            return Ok(None);
        }
        let store = self.store();
        let object = collect(store.len(), |range| {
            let found = range.into_iter().any(|slot| {
                let mut fields = store.record(slot).fields();
                fields.any(|field| {
                    matches!(
                        field.state,
                        StateView::Exact(ValueView::Other(NormalizedValue::Map(_)))
                    )
                })
            });
            if found { vec![()] } else { Vec::new() }
        });
        if !object.is_empty() {
            return Ok(None);
        }
        let mut report = Report::new(self, scale, needed, options);
        if report.room() <= 0.0 {
            return Ok(None);
        }
        // Read for the texts too long for a join.
        self.build_lists(|index| !index.is_joined());
        report.pairs(MOST_ALIKE).map(Some)
    }
}

impl<'a> Report<'a> {
    /// The pairs, keeping at most `most_alike` pairs of alike values for each
    /// record: those of a field with more are read as they are found.
    fn pairs(&mut self, most_alike: usize) -> Result<Kept> {
        self.texts = self.texts();
        self.shared = self.shared();
        self.searches = self.searches();
        (self.plans, self.lanes) = self.plan(self.index.store().len());
        let mut too_many = Vec::new();
        for field in 0..self.fields {
            let alike = match self.lexical[field] {
                Some(position) => {
                    self.alike_values((field, position), self.searched(field), most_alike)?
                }
                None => Some(Alike::default()),
            };
            if alike.is_none() {
                too_many.push(field);
            }
            self.alike.push(alike.unwrap_or_default());
        }
        crate::search::release_after(self.numbers.len() / self.fields);
        let mut kept = Kept::new(self.options.limit);
        for field in 0..self.fields {
            let block = self.block(field);
            kept = kept.merge(self.known_values(field, &block)?);
            if let Some(position) = self.lexical[field].filter(|_| too_many.contains(&field)) {
                kept = kept.merge(self.too_many_alike(field, position, &block)?);
            }
        }
        Ok(kept)
    }

    fn new(
        index: &'a SearchIndex,
        scale: &'a Scale,
        needed: f64,
        options: WeightedOptions,
    ) -> Self {
        use rayon::prelude::*;
        let fields = index.schema().fields().len();
        let store = index.store();
        let numbers: Vec<AtomicU32> = std::iter::repeat_with(|| AtomicU32::new(NONE))
            .take(store.len() * fields)
            .collect();
        let mut values = Vec::with_capacity(fields);
        for field in 0..fields {
            values.push(Values::new((index, scale), field, &numbers));
        }
        let numbers: Vec<u32> = numbers.into_iter().map(AtomicU32::into_inner).collect();
        let classes = Classes::new(&numbers, fields);
        if rayon::current_thread_index().is_some() {
            let values = values.par_iter_mut();
            values.for_each(|values| values.by_class(&classes));
        } else {
            for values in &mut values {
                values.by_class(&classes);
            }
        }
        let lost = |field: usize| {
            let [equal, close, partial, different] = scale.weights.fields[field].bits;
            equal.max(close).max(partial) - different
        };
        let mut order: Vec<(f64, usize)> = (0..fields).map(|field| (-lost(field), field)).collect();
        super::least_first(&mut order);
        let order: Vec<usize> = order.into_iter().map(|(_, field)| field).collect();
        let lexical = (0..fields)
            .map(|field| index.lexical.iter().position(|lane| lane.field() == field))
            .collect();
        Self {
            index,
            scale,
            options,
            needed: single(needed) - SLACK,
            fields,
            ranks: ranks(&values),
            values,
            numbers,
            classes,
            plans: Vec::new(),
            lanes: Vec::new(),
            bits: scale
                .weights
                .fields
                .iter()
                .map(|field| field.bits.map(single))
                .collect(),
            texts: Vec::new(),
            shared: Vec::new(),
            lexical,
            order,
            searches: Vec::new(),
            alike: Vec::new(),
            through: Through::default(),
        }
    }

    /// The distinct texts of each field, by number.
    fn texts(&self) -> Vec<CompactTexts> {
        let store = self.index.store();
        let compact = |field: usize| {
            if self.lexical[field].is_none() {
                return CompactTexts::default();
            }
            let values = &self.values[field];
            let described = &self.index.schema().fields()[field];
            let parts = collect(values.len(), |range| {
                let first = range.map(|value| store.record(values.first(value)).field(field));
                vec![CompactTexts::new(described, first)]
            });
            CompactTexts::join(parts)
        };
        (0..self.fields).map(compact).collect()
    }

    /// The bounds of [`Self::shared`], with that of a missing value last.
    fn shared(&self) -> Vec<Option<TextBlock>> {
        let shared = |(field, values): (usize, &Values)| {
            let position = self.lexical[field]?;
            if values.len() > values.slots.len() / SHARED {
                return None;
            }
            #[allow(clippy::cast_possible_truncation)] // Slots are below 2^30.
            let firsts = (0..values.len()).map(|value| values.first(value) as u32);
            let mut texts = TextBlock::default();
            self.index.lexical[position].fill(&mut texts, &firsts.collect::<Vec<_>>(), false);
            Some(texts)
        };
        self.values.iter().enumerate().map(shared).collect()
    }

    /// What finding the values alike one costs, for each field: the entries
    /// read by searches of a join of a sample of its values, scaled to all.
    fn searches(&self) -> Vec<[f32; 2]> {
        let store = self.index.store();
        let cost = |field: usize, position: usize, threshold: f32| {
            let values = &self.values[field];
            let stride = values.len().div_ceil(SAMPLED).max(1);
            let filed = |slot: usize| {
                let number = self.numbers(slot)[field];
                let value = (number & VALUE) as usize;
                number != NONE && value.is_multiple_of(stride) && values.first(value) == slot
            };
            let lexical = &self.index.lexical[position];
            let threshold = lane_threshold(threshold);
            let Some(join) = LexicalJoin::among(lexical, store, threshold, &filed, stride) else {
                return 0.0;
            };
            let queries = (0..values.len()).step_by(values.len().div_ceil(SEARCHED).max(1));
            let searched = queries.len().max(1);
            let read: usize = queries
                .filter_map(|value| join.entries_read(lexical, store.record(values.first(value))))
                .sum();
            ENTRY_COST * single_count(read) * single_count(stride) / single_count(searched)
        };
        // One join at a time: each is built in parallel, and takes memory.
        self.lexical
            .iter()
            .enumerate()
            .map(|(field, &position)| {
                position.map_or([0.0; 2], |position| {
                    [PARTIAL_SIMILARITY, CLOSE_SIMILARITY]
                        .map(|threshold| cost(field, position, threshold))
                })
            })
            .collect()
    }

    /// The bits the levels left out may add up to: what a pair needs, less
    /// what fields that differ may give it.
    fn room(&self) -> f32 {
        let different: f32 = self.bits.iter().map(|bits| bits[3].max(0.0)).sum();
        self.needed - different
    }

    fn numbers(&self, slot: usize) -> &[u32] {
        &self.numbers[slot * self.fields..(slot + 1) * self.fields]
    }

    /// The levels the record at `slot` reads of each field against `class`.
    fn lanes(&self, slot: usize, class: usize) -> &[u8] {
        let from = (self.plans[slot] as usize * self.classes.held.len() + class) * self.fields;
        &self.lanes[from..from + self.fields]
    }

    /// The plan of each record, and the levels each plan reads of each field
    /// against each class: those it leaves out add up to less than a pair
    /// needs, at the least expected cost.
    fn plan(&self, records: usize) -> (Vec<u32>, Vec<u8>) {
        use rayon::prelude::*;
        let looks = |range: Range<usize>| -> Planned {
            let mut known = Numbered::with_hasher(FxBuildHasher);
            let mut plans = Vec::with_capacity(range.len());
            let mut looks = Vec::with_capacity(self.fields + 1);
            for slot in range {
                looks.clear();
                looks.extend((0..self.fields).map(|field| self.look(slot, field)));
                let record = self.index.store().record(slot);
                looks.push(Look {
                    held: self
                        .index
                        .store()
                        .second()
                        .is_none_or(|second| slot < second),
                    equal: i16::from(self.classes.of[slot]),
                    records: power(self.index.partition(record).len()),
                });
                #[allow(clippy::cast_possible_truncation)] // Fewer plans than slots.
                let next = known.len() as u32;
                let plan = known.get(looks.as_slice()).copied();
                plans.push(plan.unwrap_or_else(|| {
                    known.insert(looks.as_slice().into(), next);
                    next
                }));
            }
            (plans, in_order(known))
        };
        let parallel = rayon::current_thread_index().is_some();
        let parts: Vec<Planned> = if parallel {
            let tasks: Vec<_> = (0..records).step_by(TASK * 64).collect();
            let task = |from: usize| looks(from..(from + TASK * 64).min(records));
            tasks.into_par_iter().map(task).collect()
        } else {
            vec![looks(0..records)]
        };
        let mut known = Numbered::with_hasher(FxBuildHasher);
        let mut plans = Vec::with_capacity(records);
        for (numbers, found) in parts {
            let renumbered: Vec<u32> = found
                .into_iter()
                .map(|looks| {
                    #[allow(clippy::cast_possible_truncation)] // Fewer plans than slots.
                    let next = known.len() as u32;
                    *known.entry(looks).or_insert(next)
                })
                .collect();
            plans.extend(numbers.iter().map(|&number| renumbered[number as usize]));
        }
        let all = in_order(known);
        let lanes = collect(all.len(), |range| {
            let looks = all[range].iter();
            looks.flat_map(|looks| self.choose(looks)).collect()
        });
        (plans, lanes)
    }

    /// The value of `field` in the record at `slot`, as the plans see it.
    fn look(&self, slot: usize, field: usize) -> Look {
        let number = self.numbers(slot)[field];
        if number == NONE {
            return Look {
                held: false,
                equal: 0,
                records: 0,
            };
        }
        let value = (number & VALUE) as usize;
        #[allow(clippy::cast_possible_truncation)] // Weights are below 2^10 bits.
        let equal = self.values[field].equal[value].ceil() as i16;
        Look {
            held: true,
            equal,
            records: power(self.values[field].records(value).len()),
        }
    }

    /// The levels that records of these `looks` read of each field against
    /// each class.
    ///
    /// A field that is read, and proposes nothing, differs: it gives its bits
    /// for a difference, a loss, when both records surely hold it. The bits
    /// left out are counted from there.
    fn choose(&self, looks: &[Look]) -> Vec<u8> {
        let mut lanes = vec![0u8; self.classes.held.len() * self.fields];
        // Levels searched already, for a larger class: the search is paid.
        let mut searched = vec![0u8; self.fields];
        // A record finds those of its class and of the more common ones.
        let own = usize::try_from(looks[self.fields].equal).unwrap_or(0);
        for class in 0..own + usize::from(looks[self.fields].held) {
            let lanes = &mut lanes[class * self.fields..(class + 1) * self.fields];
            self.choose_for(looks, class, &searched, lanes);
            for (searched, &read) in searched.iter_mut().zip(lanes.iter()) {
                *searched |= read;
            }
        }
        lanes
    }

    /// The levels read against the records of `class`.
    ///
    /// Leaving a level out leaves out those that weigh no more, so a field
    /// has at most four choices. The best sum of costs for each amount of
    /// bits left out is kept, field after field.
    fn choose_for(&self, looks: &[Look], class: usize, searched: &[u8], lanes: &mut [u8]) {
        // What a field gives when it was read and proposed nothing.
        let least = |field: usize| {
            let different = self.bits[field][3];
            if field < 64 && self.classes.held[class] >> field & 1 == 1 {
                different
            } else {
                different.max(0.0)
            }
        };
        // Two records of a class: the earlier one finds the later one.
        let own = usize::try_from(looks[self.fields].equal) == Ok(class);
        let share = self.classes.shares[class] * if own { 0.5 } else { 1.0 };
        let pairs = count_of(looks[self.fields].records);
        let held = (0..self.fields).filter(|&field| looks[field].held);
        // Above 0: at least the room of the report.
        let room = self.needed - held.map(least).sum::<f32>();
        // The least cost of each amount, with the exact bits it leaves out.
        let mut costs = [(f32::INFINITY, 0.0f32); STEPS];
        costs[0].0 = 0.0;
        // The levels read and the state before, by field and state.
        let mut from = vec![[(0u8, 0u8); STEPS]; self.fields];
        for (field, from) in from.iter_mut().enumerate() {
            let mut next = [(f32::INFINITY, 0.0); STEPS];
            let choices = self.choices(field, looks[field], pairs, searched[field], share);
            for &(levels, bits, cost) in choices.iter().flatten() {
                let more = (bits - least(field)).max(0.0);
                for (state, &(before, left_out)) in costs.iter().enumerate() {
                    if before == f32::INFINITY {
                        continue;
                    }
                    let (total, left_out) = (before + cost, left_out + more);
                    if left_out < room {
                        let after = step(left_out / room);
                        if total < next[after].0 {
                            next[after] = (total, left_out);
                            #[allow(clippy::cast_possible_truncation)] // Below 64.
                            let before = state as u8;
                            from[after] = (levels, before);
                        }
                    }
                }
            }
            costs = next;
        }
        let mut state = (0..STEPS)
            .min_by(|&a, &b| costs[a].0.total_cmp(&costs[b].0))
            .unwrap_or(0);
        for field in (0..self.fields).rev() {
            let (levels, before) = from[field][state];
            lanes[field] = levels;
            state = usize::from(before);
        }
    }

    /// What a record can read of a field: levels, the most bits a pair can
    /// have at the levels left out, and the cost of those read against
    /// a `share` of `pairs` records. The levels of `searched` were already
    /// found, for another class.
    fn choices(
        &self,
        field: usize,
        look: Look,
        pairs: f32,
        searched: u8,
        share: f32,
    ) -> [Option<(u8, f32, f32)>; 4] {
        let every = match (look.held, self.lexical[field]) {
            (false, _) => 0,
            (true, None) => EQUAL,
            (true, Some(_)) => EQUAL | CLOSE | PARTIAL,
        };
        let mut choices = [None; 4];
        // Nothing left out: less than any field gives.
        choices[0] = Some((every, f32::NEG_INFINITY, 0.0));
        if every == 0 {
            return choices;
        }
        let chance = &self.scale.weights.fields[field].u;
        let expected = |level: Level| ALIKE_COST * single(chance[level as usize]) * pairs * share;
        let records = count_of(look.records);
        let mut levels = [
            (f32::from(look.equal), EQUAL, (records - 1.0) * share),
            (self.bits[field][1], CLOSE, expected(Level::Close)),
            (self.bits[field][2], PARTIAL, expected(Level::Partial)),
        ];
        sort_few(&mut levels, |a, b| a.0.total_cmp(&b.0).is_lt());
        // A value is searched once for all the records that hold it.
        let [partial, close] = self.searches[field].map(|cost| cost / records);
        let partial = partial * PARTIAL_COST;
        let cost = |read: u8| {
            let pairs: f32 = levels.iter().filter(|l| read & l.1 != 0).map(|l| l.2).sum();
            let search = if read & PARTIAL & !searched != 0 {
                partial
            } else if read & CLOSE != 0 && searched & (CLOSE | PARTIAL) == 0 {
                close
            } else {
                0.0
            };
            pairs + search
        };
        let mut read = every;
        choices[0] = Some((every, f32::NEG_INFINITY, cost(every)));
        for (&(bits, level, _), choice) in levels.iter().zip(&mut choices[1..]) {
            if every & level != 0 {
                read &= !level;
                *choice = Some((read, bits, cost(read)));
            }
        }
        choices
    }

    /// The pairs of records that hold one value of `field`, or two that are
    /// known to be alike, for the records that read them.
    fn known_values(&self, field: usize, block: &Block) -> Result<Kept> {
        let values = &self.values[field];
        let reading = self.readings(field);
        let long = self.long(field);
        // A task compares the records of several values, or some of one.
        let mut tasks: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let (mut first, mut held) = (0, 0);
        for value in 0..values.len() {
            let places = values.places(value);
            held += places.len();
            if places.len() > TASK {
                tasks.push((first..value, 0..usize::MAX));
                let parts = places.clone().step_by(TASK);
                tasks.extend(parts.map(|at| (value..value + 1, at..at + TASK)));
            } else if held > TASK {
                tasks.push((first..value + 1, 0..usize::MAX));
            } else {
                continue;
            }
            (first, held) = (value + 1, 0);
        }
        tasks.push((first..values.len(), 0..usize::MAX));
        // Rayon keeps a state for each part of the tasks, not for each thread.
        let desks = Mutex::new(Vec::new());
        let free = || desks.lock().unwrap_or_else(PoisonError::into_inner);
        crate::fold_queries(
            tasks,
            || Kept::new(self.options.limit),
            |mut kept, (held, part)| {
                let desk = free().pop();
                let mut desk = desk.unwrap_or_else(|| Desk {
                    marks: self.marks(),
                    lists: Vec::new(),
                    gathered: Gathered::default(),
                });
                let Desk {
                    marks,
                    lists,
                    gathered,
                } = &mut desk;
                for value in held {
                    let places = values.places(value);
                    let lefts = places.start.max(part.start)..places.end.min(part.end);
                    lists.clear();
                    if places.len() > 1 {
                        self.list(field, value, Level::Equal, lists);
                    }
                    for (other, level) in self.alike[field].of(value) {
                        self.list(field, other as usize, level, lists);
                    }
                    if lists.is_empty() {
                        continue;
                    }
                    while lefts.len() >= GATHERED && self.gather(field, lists, gathered) {
                        let others = (&*gathered.slots, &gathered.block, &*gathered.lists);
                        let state = (&mut *marks, &mut kept);
                        self.compare(field, lefts.clone(), others, (&reading, &[]), state)?;
                    }
                    let done = lefts.clone();
                    let done = self.read_long(field, done, lists, &reading, &long, &mut kept)?;
                    let others = (values.slots.as_slice(), block, lists.as_slice());
                    let state = (&mut *marks, &mut kept);
                    self.compare(field, lefts, others, (&reading, &done), state)?;
                }
                free().push(desk);
                Ok(kept)
            },
            Kept::merge,
        )
    }

    /// Adds the records of `value`, which another proposes at `level`, by
    /// class.
    fn list(&self, field: usize, value: usize, level: Level, lists: &mut Vec<List>) {
        let values = &self.values[field];
        let classes = self.classes.split(&values.slots, values.places(value));
        lists.extend(classes.map(|(class, places)| List {
            level,
            class,
            places,
        }));
    }

    /// Takes the short ones of the `lists` of `lane` out, and puts their
    /// records one after the other, by level and class, into `gathered`: about
    /// [`PART`] of them, which stay in the cache. `false` when none is left.
    fn gather(&self, lane: usize, lists: &mut Vec<List>, gathered: &mut Gathered) -> bool {
        let Gathered {
            records,
            slots,
            block,
            lists: together,
        } = gathered;
        records.clear();
        lists.retain(|list| {
            if list.places.len() > GATHERED || records.len() >= PART {
                return true;
            }
            let slots = &self.values[lane].slots[list.places.clone()];
            let read = (list.level as u64) << 40 | (list.class as u64) << 32;
            records.extend(slots.iter().map(|&slot| read | u64::from(slot)));
            false
        });
        records.sort_unstable();
        together.clear();
        let mut start = 0;
        for list in records.chunk_by(|a, b| a >> 32 == b >> 32) {
            let places = start..start + list.len();
            start = places.end;
            together.push(List {
                level: Level::ALL[(list[0] >> 40) as usize],
                class: (list[0] >> 32 & 0xff) as usize,
                places,
            });
        }
        slots.clear();
        #[allow(clippy::cast_possible_truncation)] // The slot is the low half.
        slots.extend(records.iter().map(|&record| record as u32));
        if !slots.is_empty() {
            self.fill(block, lane, slots);
        }
        !slots.is_empty()
    }

    /// Whether the record at each place of the lists of `field` reads each
    /// level against each class, one bit each.
    fn readings(&self, field: usize) -> [Vec<u16>; 3] {
        // Many records share a plan: what it reads is gathered once.
        let classes = self.classes.held.len();
        let plans = self.lanes.len() / (classes * self.fields).max(1);
        let read: Vec<[u16; 3]> = collect(plans, |range| {
            let read = |plan: usize| {
                let mut read = [0; 3];
                let lanes = &self.lanes[plan * classes * self.fields..];
                for (class, lanes) in lanes.chunks_exact(self.fields).take(classes).enumerate() {
                    for (level, read) in read.iter_mut().enumerate() {
                        *read |= u16::from(lanes[field] >> level & 1) << class;
                    }
                }
                read
            };
            range.map(read).collect()
        });
        let slots = &self.values[field].slots;
        [Level::Equal, Level::Close, Level::Partial].map(|level| {
            collect(slots.len(), |places| {
                let slots = slots[places].iter();
                let plan = |&slot: &u32| self.plans[slot as usize] as usize;
                slots.map(|slot| read[plan(slot)][level as usize]).collect()
            })
        })
    }

    /// The pairs of the records at the places `lefts` of the lists of
    /// `field`, which hold one value, with the later records of `lists`, for
    /// those that read their level as `reading` says. The lists are places of
    /// `others`, which `block` describes; `done` tells those that each record
    /// has read already.
    fn compare(
        &self,
        field: usize,
        lefts: Range<usize>,
        (others, block, lists): (&[u32], &Block, &[List]),
        (reading, done): (&[Vec<u16>; 3], &[bool]),
        (marks, kept): (&mut Marks, &mut Kept),
    ) -> Result<()> {
        let slots = &self.values[field].slots;
        let mut from = 0;
        while from < lists.len() {
            // Lists that stay in the cache together, or a part of a long one
            // after the other.
            let mut held = 0;
            let more = lists[from..].iter().take_while(|list| {
                let fits = held == 0 || held + list.places.len() <= PART;
                held += list.places.len();
                fits
            });
            let first = from;
            let group = &lists[from..from + more.count()];
            from += group.len();
            let longest = group.iter().map(|list| list.places.len()).max();
            for part in (0..longest.unwrap_or(0)).step_by(PART) {
                for left in lefts.clone() {
                    self.compare_one(
                        (field, slots[left] as usize),
                        group.iter().zip(first..).filter_map(|(list, at)| {
                            let done = done.get((left - lefts.start) * lists.len() + at);
                            let read = reading[list.level as usize][left] >> list.class & 1 == 1
                                && done != Some(&true);
                            let start = list.places.start + part;
                            let places = start..(start + PART).min(list.places.end);
                            (read && !places.is_empty()).then(|| List {
                                places,
                                ..list.clone()
                            })
                        }),
                        (others, block),
                        (marks, kept),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Which of the records at `places` of `slots`, all of one class and in
    /// order, the one at `left` is compared with. Each pair once: from the
    /// record of the `rarer` class, which alone reads the lists of the other,
    /// or from the earlier one. Of two linked sources, those of the other.
    fn paired(
        &self,
        slots: &[u32],
        places: Range<usize>,
        left: usize,
        rarer: bool,
    ) -> Range<usize> {
        let before = |slot: usize| {
            let held = &slots[places.clone()];
            places.start + held.partition_point(|&other| (other as usize) < slot)
        };
        match self.index.store().second() {
            Some(second) if left < second => before(second)..places.end,
            Some(second) if rarer => places.start..before(second),
            Some(_) => places.end..places.end,
            None if rarer => places,
            None => before(left + 1)..places.end,
        }
    }

    /// The pairs of the record at `left` with the later records of `lists`.
    fn compare_one(
        &self,
        (lane, left): (usize, usize),
        lists: impl Iterator<Item = List>,
        (slots, block): (&[u32], &Block),
        (marks, kept): (&mut Marks, &mut Kept),
    ) -> Result<()> {
        let mut bounds: Option<Vec<Bound>> = None;
        let mut bounded = None;
        let own = usize::from(self.classes.of[left]);
        for List {
            level,
            class,
            places,
        } in lists
        {
            let places = self.paired(slots, places, left, class < own);
            let later = &slots[places.clone()];
            kept.scored += later.len();
            if later.len() < SHORT {
                for &right in later {
                    self.weigh(left, right as usize, (level, lane), None, kept)?;
                }
                continue;
            }
            let bounds = bounds.get_or_insert_with(|| self.mark(left, lane, marks));
            if bounded.replace(class) != Some(class) {
                self.bound(bounds, (left, class), lane);
            }
            for at in (places.start..places.end).step_by(BATCH) {
                let rights = &slots[at..(at + BATCH).min(places.end)];
                let mut reach =
                    self.may_reach_block(left, (level, lane), bounds, marks, (block, at));
                while reach != 0 {
                    let place = reach.trailing_zeros() as usize;
                    reach &= reach - 1;
                    if let Some(&right) = rights.get(place) {
                        self.weigh(left, right as usize, (level, lane), None, kept)?;
                    }
                }
            }
        }
        for bound in bounds.iter().flatten().filter(|bound| bound.marked) {
            let codes = &mut marks.codes[bound.field];
            let value = (bound.number & VALUE) as usize;
            codes[value] = UNKNOWN;
            for (other, _) in self.alike[bound.field].of(value) {
                codes[other as usize] = UNKNOWN;
            }
        }
        Ok(())
    }

    /// Marks for one thread, for the fields with alike values that are kept.
    fn marks(&self) -> Marks {
        let codes = self.alike.iter().zip(&self.values).map(|(alike, values)| {
            if alike.values.is_empty() {
                return Vec::new();
            }
            let mut codes = vec![UNKNOWN; values.len() + 1];
            codes[values.len()] = MISSING;
            codes
        });
        Marks {
            codes: codes.collect(),
        }
    }

    /// Marks the values alike those of the record at `left`, and gives what
    /// they tell of each field but `lane`, in the order the bounds are read.
    fn mark(&self, left: usize, lane: usize, marks: &mut Marks) -> Vec<Bound> {
        let numbers = self.numbers(left);
        let fields = self.order.iter().copied();
        let held = fields.filter(|&field| field != lane && numbers[field] != NONE);
        held.map(|field| {
            let number = numbers[field];
            let value = (number & VALUE) as usize;
            let alike = &self.alike[field];
            let known = alike.known.get(value).copied().flatten();
            let mut marked = false;
            for (other, level) in alike.of(value) {
                let near = if level == Level::Close {
                    NEAR
                } else {
                    PARTLY_NEAR
                };
                marks.codes[field][other as usize] = near;
                marked = true;
            }
            if marked {
                marks.codes[field][value] = SAME;
            }
            Bound {
                field,
                number,
                known,
                marked,
                bits: [0.0; 5],
                highest: 0.0,
                unlike: [0.0; 2],
            }
        })
        .collect()
    }

    /// The bits of `bounds` for the pairs that `lane` proposes, of the record
    /// at `left` with those of `class`. A pair at a level an earlier lane
    /// reads is found there.
    fn bound(&self, bounds: &mut [Bound], (left, class): (usize, usize), lane: usize) {
        let lanes = self.lanes(left, class);
        for bound in bounds {
            let field = bound.field;
            let earlier = self.ranks[field] < self.ranks[lane];
            let bits = |level: Level, bits: f32| {
                let read = earlier && lanes[field] >> level as u8 & 1 == 1;
                if read { ELSEWHERE } else { bits }
            };
            let value = (bound.number & VALUE) as usize;
            let [_, close, partial, different] = self.bits[field];
            let equal = bits(Level::Equal, self.values[field].equal[value]);
            let close = bits(Level::Close, close);
            let partial = bits(Level::Partial, partial);
            let not_close = match (self.lexical[field], bound.known) {
                (None, _) | (_, Some(Level::Partial)) => different,
                _ => partial.max(different),
            };
            let unknown = match (self.lexical[field], bound.known) {
                (Some(_), None) => close.max(not_close),
                _ => not_close,
            };
            bound.bits = [unknown, equal, close, partial, 0.0];
            bound.highest = bound.bits.into_iter().fold(0.0, f32::max);
            bound.unlike = [not_close, different];
        }
    }

    /// What the lists of `lane` are compared by, with a batch of nothing after
    /// the last. The texts of `lane` itself are not: a list says how alike
    /// they are.
    fn block(&self, lane: usize) -> Block {
        let mut block = Block::default();
        self.fill(&mut block, lane, &self.values[lane].slots);
        block
    }

    /// Fills `block` with what `slots` are compared by, in their order, when
    /// `lane` proposes them.
    fn fill(&self, block: &mut Block, lane: usize, slots: &[u32]) {
        use rayon::prelude::*;
        let parallel = slots.len() > TASK * 16 && rayon::current_thread_index().is_some();
        block.numbers.resize_with(self.fields, Vec::new);
        block.texts.resize_with(self.fields, || None);
        for (field, numbers) in block.numbers.iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation)] // Fewer values than slots.
            let missing = self.values[field].len() as u32;
            let number = |&slot: &u32| match self.numbers(slot as usize)[field] {
                NONE => missing,
                number => number,
            };
            numbers.clear();
            if parallel {
                slots.par_iter().map(number).collect_into_vec(numbers);
            } else {
                numbers.extend(slots.iter().map(number));
            }
            numbers.extend([missing; BATCH]);
        }
        for (field, texts) in block.texts.iter_mut().enumerate() {
            let known = field == lane || self.alike[field].complete || self.shared[field].is_some();
            if let Some(position) = self.lexical[field].filter(|_| !known) {
                let texts = texts.get_or_insert_default();
                self.index.lexical[position].fill(texts, slots, parallel);
            }
        }
    }

    /// The first bound of [`Self::may_reach`] and most of the second, for the
    /// [`BATCH`] records of `block` from `first`: one bit each, in order. The
    /// places after the last record are to be ignored.
    ///
    /// The numbers tell first, with the marks of the record at `left`; the
    /// texts of the fields they leave unsure are read only when they must.
    #[allow(clippy::needless_bitwise_bool)] // Without branches, by several at once.
    fn may_reach_block(
        &self,
        left: usize,
        (level, lane): (Level, usize),
        bounds: &[Bound],
        marks: &Marks,
        (block, first): (&Block, usize),
    ) -> u32 {
        let shared = match level {
            Level::Equal => self.values[lane].equal[(self.numbers(left)[lane] & VALUE) as usize],
            _ => self.bits[lane][level as usize],
        };
        let start = shared + bounds.iter().map(|bound| bound.highest).sum::<f32>();
        let mut most = [start; BATCH];
        let reaching = |most: &[f32; BATCH]| {
            let places = most.iter().enumerate();
            places.fold(0, |reach, (place, &most)| {
                reach | u32::from(most >= self.needed) << place
            })
        };
        for bound in bounds {
            let others = &block.numbers[bound.field][first..first + BATCH];
            if bound.marked {
                let codes = &marks.codes[bound.field];
                for (most, &other) in most.iter_mut().zip(others) {
                    let code = codes[(other & VALUE) as usize];
                    *most += bound.bits[usize::from(code)] - bound.highest;
                }
            } else {
                #[allow(clippy::cast_possible_truncation)]
                let missing = self.values[bound.field].len() as u32;
                let [unknown, equal, ..] = bound.bits;
                for (most, &other) in most.iter_mut().zip(others) {
                    let mut bits = if other == bound.number {
                        equal
                    } else {
                        unknown
                    };
                    bits = if other == missing { 0.0 } else { bits };
                    *most += bits - bound.highest;
                }
            }
        }
        let mut reach = reaching(&most);
        for bound in bounds
            .iter()
            .filter(|bound| bound.bits[0] > bound.unlike[1])
        {
            if reach == 0 {
                break;
            }
            let field = bound.field;
            let others = &block.numbers[field][first..first + BATCH];
            let (signatures, sizes) = match (&self.shared[field], &block.texts[field]) {
                _ if self.alike[field].complete => continue,
                (Some(texts), _) => texts.read(|place| (others[place] & VALUE) as usize),
                (None, Some(texts)) => texts.read(|place| first + place),
                (None, None) => continue,
            };
            let Some(position) = self.lexical[field] else {
                continue;
            };
            let index = &self.index.lexical[position];
            let similar = index.most_similar_block(left, (&signatures, &sizes));
            #[allow(clippy::cast_possible_truncation)]
            let missing = self.values[field].len() as u32;
            let [partial, close] = [PARTIAL_SIMILARITY, CLOSE_SIMILARITY].map(lane_threshold);
            let lost = bound
                .unlike
                .map(|bits| bits - bound.bits[usize::from(UNKNOWN)]);
            let codes = bound.marked.then(|| marks.codes[field].as_slice());
            for ((most, &other), &similar) in most.iter_mut().zip(others).zip(&similar) {
                let number = (other & VALUE) as usize;
                let unknown = (other != bound.number)
                    & (other != missing)
                    & ((bound.number | other) & INITIALS == 0)
                    & (bound.number & other & WITHIN == 0)
                    & codes.is_none_or(|codes| codes[number] == UNKNOWN);
                let mut less = if similar >= close { 0.0 } else { lost[0] };
                less = if similar >= partial { less } else { lost[1] };
                *most += if unknown { less } else { 0.0 };
            }
            reach = reaching(&most);
        }
        reach
    }

    /// The values of `field` whose likenesses are to be found.
    fn searched(&self, field: usize) -> Searched {
        let values = &self.values[field];
        let [_, close_read, partial_read] = self.readings(field);
        let asks = |value: usize| {
            let places = values.places(value);
            let read = |reading: &[u16]| reading[places.clone()].iter().any(|&read| read != 0);
            if read(&partial_read) {
                Some(Level::Partial)
            } else {
                read(&close_read).then_some(Level::Close)
            }
        };
        let mut asked = collect(values.len(), |range| range.map(asks).collect());
        let every = self.searches[field][0] * single_count(values.len());
        let records = single_count(self.numbers.len() / self.fields);
        let cheap = every > 0.0 && every <= COMPLETED * records;
        let partial = asked
            .iter()
            .filter(|&&from| from == Some(Level::Partial))
            .count();
        if cheap || partial > values.len() / 2 {
            asked.fill(Some(Level::Partial));
        }
        Searched::new(asked)
    }

    /// Calls `visit` with values of `field` and those alike each, in tasks,
    /// until `done`: the level searched from, and whether the other values are
    /// to be told of the first one too.
    fn for_each_alike<A: Send>(
        &self,
        (field, position): (usize, usize),
        searched: &Searched,
        done: impl Fn() -> bool + Sync + Send,
        init: impl Fn() -> A + Sync + Send,
        visit: impl Fn(&mut A, (Level, bool), u32, Vec<(u32, Level)>) -> Result<()> + Sync + Send,
        merge: impl Fn(A, A) -> A + Sync + Send,
    ) -> Result<A> {
        let values = &self.values[field];
        let mut state = init();
        let levels = [
            (Level::Partial, PARTIAL_SIMILARITY),
            (Level::Close, CLOSE_SIMILARITY),
        ];
        let queries = searched.queries.iter().zip(searched.once);
        for ((queries, once), (level, threshold)) in queries.zip(levels) {
            if queries.is_empty() {
                continue;
            }
            let store = self.index.store();
            let threshold = lane_threshold(threshold);
            let lexical = &self.index.lexical[position];
            let filed = |slot: usize| {
                let number = self.numbers(slot)[field];
                number != NONE && values.first((number & VALUE) as usize) == slot
            };
            let join = if queries.len() < values.len() / FEW_ASK {
                #[allow(clippy::cast_possible_truncation)] // Slots are below 2^30.
                let asking = queries
                    .iter()
                    .map(|&value| values.first(value as usize) as u32);
                let asking: Vec<u32> = asking.collect();
                LexicalJoin::asked_by(lexical, store, threshold, &filed, &asking)
            } else {
                LexicalJoin::among(lexical, store, threshold, &filed, 1)
            };
            let tasks = queries.chunks(TASK / 4).map(<[u32]>::to_vec).collect();
            let found = crate::fold_queries(
                tasks,
                &init,
                |mut state, queries: Vec<u32>| {
                    for value in queries {
                        if done() {
                            break;
                        }
                        let search = (join.as_ref(), &self.texts[field]);
                        let list = self.alike(field, position, value, search, (threshold, once))?;
                        visit(&mut state, (level, once), value, list)?;
                    }
                    Ok(state)
                },
                &merge,
            )?;
            state = merge(state, found);
        }
        Ok(state)
    }

    /// The values alike each one of `field` that is `searched` for, or `None`
    /// when they are more than `most_alike` for each record.
    fn alike_values(
        &self,
        (field, position): (usize, usize),
        searched: Searched,
        most_alike: usize,
    ) -> Result<Option<Alike>> {
        let most = most_alike * (self.numbers.len() / self.fields);
        let total = AtomicUsize::new(0);
        let pairs = self.for_each_alike(
            (field, position),
            &searched,
            || total.load(Ordering::Relaxed) > most,
            Vec::new,
            |parts: &mut Vec<Vec<(u32, u32)>>, (from, once), value, list| {
                // Whether too many are found does not depend on the threads.
                if total.fetch_add(list.len(), Ordering::Relaxed) + list.len() > most {
                    return Ok(());
                }
                if parts.is_empty() {
                    parts.push(Vec::new());
                }
                let part = &mut parts[0];
                let asks = searched.asks(value, from);
                for (other, level) in list {
                    let partly = if level == Level::Partial { PARTLY } else { 0 };
                    match (asks, once && searched.asks(other, from)) {
                        (true, true) => part.push((value | BOTH, other | partly)),
                        (true, false) => part.push((value, other | partly)),
                        (false, true) => part.push((other, value | partly)),
                        (false, false) => {}
                    }
                }
                Ok(())
            },
            |mut parts, others| {
                parts.extend(others);
                parts
            },
        )?;
        let kept = total.into_inner() <= most;
        Ok(kept.then(|| Alike::new(self.values[field].len(), pairs, searched.asked)))
    }

    /// The pairs of records whose values of `field` are close or partly
    /// alike, when those values are too many to be kept.
    fn too_many_alike(&self, field: usize, position: usize, block: &Block) -> Result<Kept> {
        let reading = self.readings(field);
        let values = &self.values[field];
        let searched = self.searched(field);
        let (kept, _) = self.for_each_alike(
            (field, position),
            &searched,
            || false,
            || (Kept::new(self.options.limit), self.marks()),
            |(kept, marks), (from, once), value, found| {
                let mut lists = Vec::new();
                let slots = values.slots.as_slice();
                if searched.asks(value, from) {
                    for &(other, level) in &found {
                        self.list(field, other as usize, level, &mut lists);
                    }
                    let own = values.places(value as usize);
                    self.compare(
                        field,
                        own,
                        (slots, block, &lists),
                        (&reading, &[]),
                        (marks, kept),
                    )?;
                }
                let told = |&(other, _): &(u32, Level)| once && searched.asks(other, from);
                for (other, level) in found.into_iter().filter(told) {
                    lists.clear();
                    self.list(field, value as usize, level, &mut lists);
                    let others = values.places(other as usize);
                    self.compare(
                        field,
                        others,
                        (slots, block, &lists),
                        (&reading, &[]),
                        (marks, kept),
                    )?;
                }
                Ok(())
            },
            |(kept, marks), (other, _)| (kept.merge(other), marks),
        )?;
        Ok(kept)
    }

    /// The other values of the partition at least partly alike `value`, from
    /// `threshold` up, with their level; with `later`, those only whose first
    /// record comes after that of `value`.
    fn alike(
        &self,
        field: usize,
        position: usize,
        value: u32,
        (join, texts): (Option<&LexicalJoin>, &CompactTexts),
        (threshold, later): (f32, bool),
    ) -> Result<Vec<(u32, Level)>> {
        let values = &self.values[field];
        let store = self.index.store();
        let first = values.first(value as usize);
        let query = store.record(first);
        let lexical = &self.index.lexical[position];
        let (every, from) = (usize::MAX, if later { first + 1 } else { 0 });
        // A removed record has no number.
        let number = |slot: u32| match self.numbers(slot as usize)[field] {
            NONE => None,
            number => Some(number & VALUE),
        };
        let mut others: Vec<u32> = Vec::new();
        // Slots of any record of a value; a join only holds the first one.
        let mut any: Vec<u32> = Vec::new();
        let joined =
            join.and_then(|join| join.candidates(lexical, (query, Some(first)), every, from));
        if let Some((slots, _)) = joined {
            others.extend(slots.into_iter().filter_map(number));
        } else {
            let found = lexical.search_from(store, query, threshold, every, from)?;
            let slots = found.matches.iter().map(|found| found.slot);
            // Slots are below 2^30, checked by the caller.
            any.extend(slots.filter_map(|slot| u32::try_from(slot).ok()));
        }
        let acronyms = self.index.acronyms.iter();
        for acronyms in acronyms.filter(|lane| lane.field() == field) {
            for slots in acronyms.lists(store, query) {
                any.extend(slots);
            }
        }
        let partly = threshold <= PARTIAL_SIMILARITY;
        if partly {
            let contained = self.index.contained()[field].lists(self.index, (first, field));
            any.extend(contained.into_iter().flatten());
        }
        if !any.is_empty() {
            let later = |&other: &u32| values.first(other as usize) >= from;
            others.extend(any.into_iter().filter_map(number).filter(later));
            others.sort_unstable();
            others.dedup();
        }
        let partition = values.partition(value);
        let described = &self.index.schema().fields()[field];
        let compact = texts.query(value as usize);
        Ok(others
            .into_iter()
            .filter(|&other| other != value && partition.contains(&other))
            .filter_map(|other| {
                // Not that of the search alone: distinct words lower it.
                let compare = || {
                    let other = store.record(values.first(other as usize));
                    field_similarity(described, &query.field(field), &other.field(field))
                };
                let similarity = match &compact {
                    Some(compact) => compact.similarity(other as usize, threshold, compare),
                    None => compare(),
                };
                let level = similarity
                    .filter(|&similarity| similarity >= threshold)
                    .map_or(Level::Different, |found| Level::of(found, || false));
                if level != Level::Different {
                    return Some((other, level));
                }
                let contains = || {
                    let slot = values.first(other as usize);
                    self.index.contains(field, first, slot)
                };
                (partly && contains()).then_some((other, Level::Partial))
            })
            .collect())
    }

    /// Keeps the pair if it reaches the minimum and no earlier lane of `left`
    /// proposes it; `lane` is the one that does. Of a list read through second
    /// fields, those of `second`, its field is also to be the first.
    fn weigh(
        &self,
        left: usize,
        right: usize,
        (level, lane): (Level, usize),
        second: Option<(usize, &[u8])>,
        kept: &mut Kept,
    ) -> Result<()> {
        if !self.may_reach(left, right, (level, lane)) {
            return Ok(());
        }
        let (searching, found) = (left, right);
        let (left, right) = (left.min(right), left.max(right));
        let weight = self.scale.weight(self.index, left, right)?;
        if self.scale.weights.probability(weight) < self.options.min_probability {
            return Ok(());
        }
        let Some(score) = self.index.pair_score(left, right)? else {
            return Ok(());
        };
        let lanes = self.lanes(searching, usize::from(self.classes.of[found]));
        let mut first = self.first_lane(searching, found, lanes)? == Some(lane);
        if let Some((field, lanes)) = second.filter(|_| first) {
            first = self.first_lane(searching, found, lanes)? == Some(field);
        }
        if first {
            kept.keep(Ranked {
                weight,
                left,
                right,
                score,
            });
        }
        Ok(())
    }

    /// The field of the first of the `lanes` of `left` that proposes `right`.
    fn first_lane(&self, left: usize, right: usize, lanes: &[u8]) -> Result<Option<usize>> {
        let mut first: Option<usize> = None;
        self.index
            .similarities(left, right, &mut |field, similarity| {
                let Some(similarity) = similarity else {
                    return;
                };
                let level = super::level(self.index, field, left, right, similarity);
                let read = level != Level::Different && lanes[field] & 1 << level as u8 != 0;
                if read && first.is_none_or(|found| self.ranks[field] < self.ranks[found]) {
                    first = Some(field);
                }
            })?;
        Ok(first)
    }

    /// Whether a pair at `level` on one field may weigh what is needed: first
    /// from the numbers of its values, then from the bounds of its texts.
    fn may_reach(&self, left: usize, right: usize, (level, lane): (Level, usize)) -> bool {
        let (a, b) = (self.numbers(left), self.numbers(right));
        let mut most = 0.0f32;
        for (field, (&x, &y)) in a.iter().zip(b).enumerate() {
            if x == NONE || y == NONE {
                continue;
            }
            let bits = &self.bits[field];
            most += if x == y {
                self.values[field].equal[(x & VALUE) as usize]
            } else if field == lane {
                bits[level as usize]
            } else if self.lexical[field].is_some() {
                bits[1].max(bits[2]).max(bits[3])
            } else {
                bits[3]
            };
        }
        if most < self.needed {
            return false;
        }
        // The first fields found to differ, one bit each.
        let mut told = 0u64;
        for (field, (&x, &y)) in a.iter().zip(b).enumerate() {
            let Some(position) = self.lexical[field] else {
                continue;
            };
            if x == y || x == NONE || y == NONE || field == lane || untold(x, y) {
                continue;
            }
            let threshold = lane_threshold(PARTIAL_SIMILARITY);
            if !self.index.lexical[position].may_reach(left, right, threshold) {
                let bits = &self.bits[field];
                most += bits[3] - bits[1].max(bits[2]).max(bits[3]);
                told |= if field < 64 { 1 << field } else { 0 };
                if most < self.needed {
                    return false;
                }
            }
        }
        // Then from the texts themselves: few pairs are left. The exact weight
        // tells for the fields from the 65th on.
        let store = self.index.store();
        for &field in self.order.iter().filter(|&&field| field < 64) {
            let (x, y) = (a[field], b[field]);
            if told >> field & 1 == 1
                || self.lexical[field].is_none()
                || x == y
                || x == NONE
                || y == NONE
                || field == lane
            {
                continue;
            }
            let described = &self.index.schema().fields()[field];
            let compare = || {
                let [left, right] = [left, right].map(|slot| store.record(slot).field(field));
                field_similarity(described, &left, &right)
            };
            let texts = &self.texts[field];
            let [x, y] = [x, y].map(|number| (number & VALUE) as usize);
            let similarity = match texts.query(x) {
                Some(text) => text.similarity(y, PARTIAL_SIMILARITY, compare),
                None => compare(),
            };
            let bits = &self.bits[field];
            let mut level = similarity.map_or(Level::Different, |found| Level::of(found, || false));
            if level == Level::Different && self.index.contains(field, left, right) {
                level = Level::Partial;
            }
            most += bits[level as usize] - bits[1].max(bits[2]).max(bits[3]);
            if most < self.needed {
                return false;
            }
        }
        true
    }
}

/// Whether two values may be alike although their letters say no.
fn untold(x: u32, y: u32) -> bool {
    (x | y) & INITIALS != 0 || x & y & WITHIN != 0
}

/// The rank of each field by the pairs of its lists of equal values, the
/// fewest first.
fn ranks(values: &[Values]) -> Vec<usize> {
    let pairs = |field: &usize| -> u64 {
        let ends = values[*field].starts.windows(2);
        ends.map(|ends| u64::from(ends[1] - ends[0]).pow(2)).sum()
    };
    let mut fields: Vec<usize> = (0..values.len()).collect();
    sort_by_numbers(&mut fields, |field| (pairs(field), 0));
    let mut ranks = vec![0; fields.len()];
    for (rank, field) in fields.into_iter().enumerate() {
        ranks[field] = rank;
    }
    ranks
}

#[allow(clippy::cast_precision_loss)] // An estimate, or a small count.
fn single_count(count: usize) -> f32 {
    count as f32
}

/// The keys of `numbered` by number, from 0 without a gap.
fn in_order(numbered: Numbered) -> Vec<Box<[Look]>> {
    let mut keys = vec![Box::default(); numbered.len()];
    for (key, number) in numbered {
        keys[number as usize] = key;
    }
    keys
}

/// The largest power of two that is at most `count`.
#[allow(clippy::cast_possible_truncation)] // Below 64.
fn power(count: usize) -> u8 {
    count.max(1).ilog2() as u8
}

/// The middle of the counts of that power.
fn count_of(power: u8) -> f32 {
    if power == 0 {
        1.0
    } else {
        (f32::from(power) + 0.5).exp2()
    }
}

/// The state of a `share` of the room, below 1.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn step(share: f32) -> usize {
    ((share * single_count(STEPS)) as usize).min(STEPS - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use univo_core::{FieldPath, Map, Schema, Text, Value, prepare};

    /// Names, codes, misspellings and acronyms in two partitions, each value
    /// held by several records and in turns: a value is then listed by records
    /// that are not its first.
    fn index() -> SearchIndex {
        let path = |name: &str| FieldPath::parse(name).unwrap();
        let schema = Schema::builder()
            .partition_by(path("country"))
            .text(path("name"), Text::default())
            .build()
            .unwrap();
        let mut names = vec!["1987-03-14".to_owned(), "école du nord".into()];
        for town in ["lyon", "paris", "lille", "nantes", "brest", "rennes"] {
            names.extend([town.to_owned(), format!("port of {town}, north quay")]);
            let institute = format!("national institute of rare earths in {town}");
            let initials = format!("nire{}", &town[..1]);
            names.extend([institute.replace("earth", "eart"), institute, initials]);
            for code in ["ab12 3cd", "ab12 3ce", "ab21 3cd", "1987-03-15"] {
                names.push(format!("{}{code}", &town[..1]));
            }
        }
        let turns = names.iter().rev().chain(&names).chain(names.iter().rev());
        let records = turns.enumerate().map(|(at, name)| {
            let country = if at % 5 == 0 { "be" } else { "fr" };
            let entries = [("country", country), ("name", name)];
            let entries = entries.map(|(key, text)| (key.into(), Value::Str(text.into())));
            prepare(&schema, &Value::Map(Map::new(entries.into()).unwrap())).unwrap()
        });
        let records = records.collect();
        let mut index = SearchIndex::new(schema, 1_000, None).unwrap();
        index.add(records).unwrap();
        index
    }

    #[test]
    fn each_value_finds_the_later_ones_alike_once() {
        let index = index();
        // Every text that holds another, although no other field confirms any.
        index.contained();
        let slots: Vec<usize> = index.store().active_slots().collect();
        let (weights, _) = index.fit_weights(&slots, false).unwrap();
        let scale = index.scale(weights);
        let options = WeightedOptions {
            min_probability: 0.5,
            limit: 1_000,
            max_entries: usize::MAX,
            every_lane: false,
        };
        let mut report = Report::new(&index, &scale, 1.0, options);
        report.texts = report.texts();
        report.shared = report.shared();
        let values = &report.values[0];
        let store = index.store();
        let position = report.lexical[0].unwrap();
        let filed = |slot: usize| {
            let number = report.numbers(slot)[0];
            values.first((number & VALUE) as usize) == slot
        };
        let (mut acronyms, mut contained) = (0, 0);
        for threshold in [PARTIAL_SIMILARITY, CLOSE_SIMILARITY].map(lane_threshold) {
            let lexical = &index.lexical[position];
            let join = LexicalJoin::among(lexical, index.store(), threshold, &filed, 1).unwrap();
            for (value, later) in (0..values.len()).flat_map(|v| [(v, true), (v, false)]) {
                let first = values.first(value);
                let alike = |other: usize| {
                    let slot = values.first(other);
                    let field = &index.schema().fields()[0];
                    let [a, b] = [first, slot].map(|slot| store.record(slot).field(0));
                    let mut similarity = field_similarity(field, &a, &b)?;
                    if threshold < 0.8 && similarity < 0.7 && index.contains(0, first, slot) {
                        similarity = PARTIAL_SIMILARITY;
                    }
                    let kept = other != value
                        && similarity >= threshold
                        && store.record(slot).partition() == store.record(first).partition()
                        && (!later || slot > first);
                    #[allow(clippy::cast_possible_truncation)]
                    kept.then(|| (other as u32, Level::of(similarity, || false)))
                };
                let expected: Vec<_> = (0..values.len()).filter_map(alike).collect();
                for join in [Some(&join), None] {
                    let search = (join, &report.texts[0]);
                    #[allow(clippy::cast_possible_truncation)]
                    let value = value as u32;
                    let mut found = report
                        .alike(0, position, value, search, (threshold, later))
                        .unwrap();
                    found.sort_unstable_by_key(|&(other, _)| other);
                    assert_eq!(found, expected, "{value} {threshold} {later}");
                }
                let text = |value: usize| store.record(values.first(value)).field(0).state;
                let short = |state| matches!(state, StateView::Text(text) if text.len() == 5);
                let others = expected.iter().map(|&(other, _)| other as usize);
                let held = |&other: &usize| index.contains(0, first, values.first(other));
                contained += others.clone().filter(held).count();
                acronyms += others.filter(|&other| short(text(other))).count();
            }
        }
        assert!(acronyms > 10, "{acronyms}");
        assert!(contained > 50, "{contained}");
    }

    #[test]
    fn each_value_knows_once_those_alike_from_the_level_it_asks() {
        let index = index();
        let slots: Vec<usize> = index.store().active_slots().collect();
        let (weights, _) = index.fit_weights(&slots, false).unwrap();
        let scale = index.scale(weights);
        let options = WeightedOptions {
            min_probability: 0.5,
            limit: 1_000,
            max_entries: usize::MAX,
            every_lane: false,
        };
        let mut report = Report::new(&index, &scale, 1.0, options);
        report.texts = report.texts();
        report.shared = report.shared();
        let position = report.lexical[0].unwrap();
        let count = report.values[0].len();
        let (partial, close) = (Some(Level::Partial), Some(Level::Close));
        let alike = |asked: Vec<Option<Level>>| {
            let searched = Searched::new(asked);
            let once = searched.once;
            let found = report.alike_values((0, position), searched, usize::MAX >> 32);
            (found.unwrap().unwrap(), once)
        };
        let known = |alike: &Alike, value: usize| {
            let mut known: Vec<_> = alike.of(value).collect();
            known.sort_unstable_by_key(|&(other, _)| other);
            known
        };
        // The tests of the search alone say that this is complete.
        let (all, once) = alike(vec![partial; count]);
        assert_eq!(once, [true, false]);
        let mut pairs = 0;
        // Most from a close likeness, most from a partial one, and neither.
        for (asks, expected) in [
            ([close, close, partial, close, None], [false, true]),
            ([partial, close, partial, partial, None], [true, false]),
            ([partial, close, None, close, partial], [false, false]),
        ] {
            let asked: Vec<_> = (0..count).map(|value| asks[value * 7 % 5]).collect();
            let (some, once) = alike(asked.clone());
            assert_eq!(once, expected);
            for (value, &from) in asked.iter().enumerate() {
                let mut wanted = known(&all, value);
                wanted.retain(|&(_, level)| from == partial || from == Some(level));
                pairs += wanted.len();
                assert_eq!(known(&some, value), wanted, "{value} {from:?}");
            }
        }
        assert!(pairs > 300, "{pairs}");
    }

    /// Persons of two countries with typos, long mails and any fields missing, more sets
    /// of them than there are classes. When `told`, one record now and then says
    /// more than another, or less.
    fn persons(count: usize, mode: TextMode, told: bool) -> SearchIndex {
        let path = |name: &str| FieldPath::parse(name).unwrap();
        let fields = ["name", "born", "code", "town", "mail", "work"];
        let mut schema = Schema::builder().partition_by(path("country"));
        for field in fields {
            let text = Text {
                mode,
                ..Text::default()
            };
            schema = schema.text(path(field), text);
        }
        let schema = schema.build().unwrap();
        let mut state = 7usize;
        let mut below = |bound: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005) + 1_442_695;
            (state >> 33) % bound
        };
        let words = [
            "anna", "marie", "lukas", "johan", "elena", "pavel", "ingrid",
        ];
        let towns = ["lyon", "lille", "nantes", "nancy", "brest"];
        let mut records = Vec::new();
        while records.len() < count {
            let mail = words[below(7)];
            let mut name = format!("{} {}son", words[below(7)], words[below(7)]);
            if told {
                name = format!("{name} the {}th", below(200));
            }
            let person = [
                name,
                format!("19{}-0{}-1{}", 50 + below(40), 1 + below(9), below(9)),
                format!("ab{} {}cd", below(40), below(9)),
                towns[below(5)].to_owned(),
                format!("{mail}{}@{mail}.a-rather-long-name.example.org", below(300)),
                format!(
                    "national institute of {} earths in {}",
                    words[below(7)],
                    towns[below(5)]
                ),
            ];
            let initials = |text: &str| -> String {
                let words = text.split(' ').filter(|word| !["of", "in"].contains(word));
                words.filter_map(|word| word.chars().next()).collect()
            };
            for _ in 0..=below(3) {
                let country = if records.len() % 7 == 0 { "be" } else { "fr" };
                let mut entries = vec![("country".to_owned(), Value::Str(country.into()))];
                for (field, text) in fields.iter().zip(&person) {
                    let mut text = text.clone();
                    if *field == "work" && below(2) == 0 {
                        text = initials(&text);
                    } else if below(5) == 0 {
                        text.remove(below(text.len()));
                    }
                    match told.then(|| below(16)) {
                        Some(0) => text += " north",
                        Some(1) => text += " and marie",
                        Some(2 | 3) => text.truncate(4),
                        _ => {}
                    }
                    if below(4) != 0 {
                        entries.push(((*field).to_owned(), Value::Str(text)));
                    }
                }
                records.push(prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap());
            }
        }
        let mut index = SearchIndex::new(schema, 10_000, None).unwrap();
        index.add(records).unwrap();
        index
    }

    #[test]
    fn joins_within_lists_are_built_when_they_spare_more_than_they_cost() {
        let index = persons(300, TextMode::Lexical, false);
        let slots = index.store().queries();
        let scale = index.scale(index.fit_weights(&slots, false).unwrap().0);
        let options = WeightedOptions {
            min_probability: scale.weights.probability(7.0),
            limit: usize::MAX,
            max_entries: usize::MAX,
            every_lane: false,
        };
        let mut report = Report::new(&index, &scale, 7.0, options);
        report.texts = report.texts();
        report.shared = report.shared();
        report.searches = report.searches();
        (report.plans, report.lanes) = report.plan(index.store().records().len());
        // Nothing is known yet of the values alike each one.
        report.alike = (0..report.fields).map(|_| Alike::default()).collect();
        // The lists are short here: reading them through a join costs nothing.
        (report.through.least, report.through.cost) = (4, 0.0);
        let town = 3;
        let mut may = vec![true; report.fields];
        may[town] = false;
        let mut worth = |built: f32, may: &[bool]| {
            report.through.built = built;
            report.worth_joining(town, may)
        };
        assert_eq!(worth(0.0, &may), may);
        // Here the others make up for any one of them: without all but one, none
        // spares anything.
        let spared = worth(1e-3, &may);
        assert!(spared.contains(&true) && !spared[town], "{spared:?}");
        assert!(!worth(1e9, &may).contains(&true));
        assert!(!worth(1e-3, &vec![false; may.len()]).contains(&true));
        // Values that are known are looked up: a join would never be searched.
        for (alike, values) in report.alike.iter_mut().zip(&report.values) {
            alike.known = vec![Some(Level::Partial); values.len()];
        }
        assert!(!report.worth_joining(town, &may).contains(&true));
    }

    #[test]
    fn pairs_are_the_same_whatever_is_kept_and_read_at_once() {
        same_pairs(&persons(600, TextMode::Lexical, false));
    }

    #[test]
    fn pairs_by_edits_are_the_same_whatever_is_kept_and_read_at_once() {
        same_pairs(&persons(600, TextMode::Edit, false));
    }

    #[test]
    fn pairs_of_texts_that_hold_others_are_the_same_too() {
        let index = persons(900, TextMode::Lexical, true);
        let held = |contained: &super::super::Contained| {
            (0..900).filter(|&slot| contained.holds(slot)).count()
        };
        let held: Vec<usize> = index.contained().iter().map(held).collect();
        assert!(
            held.iter().filter(|&&held| held > 50).count() > 3,
            "{held:?}"
        );
        same_pairs(&index);
    }

    fn same_pairs(index: &SearchIndex) {
        let slots: Vec<usize> = index.store().active_slots().collect();
        let (weights, _) = index.fit_weights(&slots, false).unwrap();
        let scale = index.scale(weights);
        let sorted = |kept: &Kept| {
            assert_eq!(kept.total, kept.heap.len());
            let mut pairs: Vec<_> = kept.heap.iter().map(|p| (p.left, p.right)).collect();
            pairs.sort_unstable();
            pairs
        };
        let mut total = 0;
        for needed in [5.0, 12.0] {
            let options = |every_lane| WeightedOptions {
                min_probability: scale.weights.probability(needed),
                limit: usize::MAX,
                max_entries: usize::MAX,
                every_lane,
            };
            let every = index.pairs_by_search(&scale, needed, options(true), false, &slots);
            let every = sorted(&every.unwrap());
            for most_alike in [0, MOST_ALIKE * 100] {
                let mut scored = Vec::new();
                // As usual: no list is long. Then every list, whatever it costs,
                // with a join of every field or none.
                let every_list = |selective| Through {
                    least: 2,
                    cost: 0.0,
                    selective,
                    built: 0.0,
                };
                let settings = [None, Some(every_list(f32::MAX)), Some(every_list(0.0))];
                for through in settings {
                    let mut report = Report::new(index, &scale, needed, options(false));
                    assert_eq!(report.classes.held.len(), CLASSES);
                    let selective = through.map_or(0.0, |through| through.selective);
                    report.through = through.unwrap_or_default();
                    let kept = report.pairs(most_alike).unwrap();
                    assert_eq!(sorted(&kept), every, "{needed} {through:?}");
                    scored.push(kept.scored);
                    let kept = report.alike.iter().filter(|alike| !alike.values.is_empty());
                    assert_eq!(kept.count() > 0, most_alike > 0, "{needed} {most_alike}");
                    let joins = (0..report.fields).map(|field| report.long(field).joined());
                    let joined = joins.sum::<usize>() > 0;
                    assert!(joined || selective == 0.0 || most_alike > 0);
                    assert!(!joined || selective > 0.0);
                }
                assert!(scored[1] < scored[0], "{needed} {most_alike} {scored:?}");
            }
            total += every.len();
        }
        assert!(total > 500, "{total}");
    }
}
