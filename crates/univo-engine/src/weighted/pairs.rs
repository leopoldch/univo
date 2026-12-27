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
//! others, those that hold the same fields ([`Classes`]).
//!
//! - **Equal values** are read from the records of each value.
//! - **Close and partial likenesses** depend on the two values only: each
//!   field is joined once over its distinct values, whatever the number of
//!   records that hold them, then the records of two alike values are
//!   paired.
//!
//! Most pairs so proposed share one value and nothing else. The numbers of
//! their values, then the sizes and signatures of their texts, bound what
//! they can weigh, and only the pairs that may reach the minimum are compared.
//! The bounds never reject a pair that reaches it, and the weight that
//! decides is the one every other path computes: the report is the same.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use univo_core::{
    CLOSE_SIMILARITY, FieldKind, FieldState, Level, NormalizedValue, PARTIAL_SIMILARITY, Result,
    TextMode, field_similarity, has_value, partition_fingerprint,
};

use super::{Kept, Ranked, Scale, WeightedOptions};
use crate::SearchIndex;
use crate::lexical::join::LexicalJoin;
use crate::lexical::{BATCH, TextBlock};
use crate::search::lane_threshold;

/// The number of a missing value.
const NONE: u32 = u32::MAX;
/// Set in the number of a value whose text has initials: it may be alike an
/// acronym, which the bounds on its letters do not know.
const INITIALS: u32 = 1 << 31;
/// Bits added to every bound against rounding.
const SLACK: f32 = 1e-3;
/// Steps the bits left out are counted in, rounded up.
const STEPS: usize = 128;
/// Values joined, and searched in that join, to estimate what searching the
/// join of a field costs.
const SAMPLED: usize = 16_384;
const SEARCHED: usize = 256;
/// Cost of reading an entry of a join, a pair of a list of equal values being
/// 1.
const ENTRY_COST: f32 = 0.3;
/// Records, or values, one task reads.
const TASK: usize = 256;

const EQUAL: u8 = 1 << Level::Equal as u8;
const CLOSE: u8 = 1 << Level::Close as u8;
const PARTIAL: u8 = 1 << Level::Partial as u8;

/// Cost of a pair of records with alike values, whose lists are short and
/// each in its own place in memory, a pair of a list of equal values being 1.
const ALIKE_COST: f32 = 4.0;
/// Records from which a list is compared by batches.
const SHORT: usize = 8;
/// Records of a list one task compares with the others: they stay in the
/// cache, and a very common value is shared among the threads.
const PART: usize = 2_048;
/// Classes of records at most.
const CLASSES: usize = 8;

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
struct Block {
    numbers: Vec<Vec<u32>>,
    texts: Vec<Option<TextBlock>>,
}

/// A value as the choice of lanes sees it. Records whose values look the same
/// share a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Look {
    held: bool,
    /// Bits an equal value adds, in halves, rounded up.
    equal: i16,
    /// Records that hold the value, as a power of the square root of two.
    records: u8,
}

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
        let mut counts = BTreeMap::<u64, usize>::new();
        for numbers in numbers.chunks_exact(fields) {
            *counts.entry(held(numbers)).or_default() += 1;
        }
        let mut sets: Vec<(usize, u64)> = counts.into_iter().map(|(set, n)| (n, set)).collect();
        sets.sort_unstable_by(|a, b| b.cmp(a));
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
        let of = numbers.chunks_exact(fields).map(|numbers| {
            let set = held(numbers);
            let class = own.iter().position(|&other| other == set);
            #[allow(clippy::cast_possible_truncation)] // At most CLASSES.
            let class = class.unwrap_or(classes.len() - 1) as u8;
            class
        });
        let of: Vec<u8> = of.collect();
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
}

impl Values {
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
        let mut rest = self.slots.as_mut_slice();
        let sizes = self.starts.windows(2).map(|ends| ends[1] - ends[0]);
        for size in sizes {
            let (records, after) = std::mem::take(&mut rest).split_at_mut(size as usize);
            records.sort_by_key(|&slot| classes.of[slot as usize]);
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
    /// Fields in the order the bounds of a block read them: those whose
    /// difference takes the most away first.
    order: Vec<usize>,
    /// partial likeness, and from a close one.
    searches: Vec<[f32; 2]>,
}

/// Runs `make` over ranges of [`TASK`] that cover `0..len`, in parallel
/// inside a Rayon pool, and joins the results in order.
fn collect<T: Send>(len: usize, make: impl Fn(Range<usize>) -> Vec<T> + Sync + Send) -> Vec<T> {
    use rayon::prelude::*;
    if rayon::current_thread_index().is_none() {
        return make(0..len);
    }
    let parts: Vec<Vec<T>> = (0..len.div_ceil(TASK * 16))
        .into_par_iter()
        .map(|task| make(task * TASK * 16..((task + 1) * TASK * 16).min(len)))
        .collect();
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
        if options.every_lane || !unlimited || self.store().len() >= INITIALS as usize {
            return Ok(None);
        }
        let schema = self.schema().fields();
        let semantic = |kind: &FieldKind| matches!(kind, FieldKind::Text(text) if text.mode == TextMode::Semantic);
        if schema.iter().any(|field| semantic(&field.kind)) {
            return Ok(None);
        }
        let records = self.store().records();
        let object = collect(records.len(), |range| {
            let found = range.into_iter().any(|slot| {
                let mut fields = records[slot].fields().iter();
                fields
                    .any(|field| matches!(field.state, FieldState::Exact(NormalizedValue::Map(_))))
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
        report.searches = report.searches();
        (report.plans, report.lanes) = report.plan(records.len());
        let mut kept = Kept::new(options.limit);
        for field in 0..report.fields {
            let block = report.block(field);
            kept = kept.merge(report.equal_values(field, &block)?);
            if let Some(position) = report.lexical[field] {
                kept = kept.merge(report.alike_values(field, position, &block)?);
            }
        }
        Ok(Some(kept))
    }
}

impl<'a> Report<'a> {
    fn new(
        index: &'a SearchIndex,
        scale: &'a Scale,
        needed: f64,
        options: WeightedOptions,
    ) -> Self {
        let fields = index.schema().fields().len();
        let records = index.store().records();
        let mut numbers = vec![NONE; records.len() * fields];
        let mut values = Vec::with_capacity(fields);
        for (field, described) in index.schema().fields().iter().enumerate() {
            let mut keyed: Vec<(u64, u64, u32)> = collect(records.len(), |range| {
                range
                    .filter(|&slot| index.store().is_active(slot))
                    .filter_map(|slot| {
                        let prepared = &records[slot].fields()[field];
                        let key = has_value(described, prepared)
                            .then(|| prepared.value_key())
                            .flatten()?;
                        // Slots are below 2^31, checked by the caller.
                        #[allow(clippy::cast_possible_truncation)]
                        Some((partition_fingerprint(&records[slot]), key, slot as u32))
                    })
                    .collect()
            });
            if rayon::current_thread_index().is_some() {
                rayon::slice::ParallelSliceMut::par_sort_unstable(keyed.as_mut_slice());
            } else {
                keyed.sort_unstable();
            }
            let (mut starts, mut equal) = (Vec::new(), Vec::new());
            let mut last = None;
            // Fewer values than slots.
            #[allow(clippy::cast_possible_truncation)]
            for (place, &(partition, key, slot)) in keyed.iter().enumerate() {
                let slot = slot as usize;
                if last != Some((partition, key)) {
                    last = Some((partition, key));
                    starts.push(place as u32);
                    let share = scale.common(index, field, slot).map(|(_, share)| share);
                    equal.push(single(
                        scale.weights.fields[field].weight(Level::Equal, share),
                    ));
                }
                let keys = records[slot].fields()[field].acronym_keys();
                let initials = if keys.initials == [0; 2] { 0 } else { INITIALS };
                numbers[slot * fields + field] = (equal.len() - 1) as u32 | initials;
            }
            #[allow(clippy::cast_possible_truncation)]
            starts.push(keyed.len() as u32);
            values.push(Values {
                starts,
                slots: keyed.into_iter().map(|(_, _, slot)| slot).collect(),
                equal,
            });
        }
        let classes = Classes::new(&numbers, fields);
        for values in &mut values {
            values.by_class(&classes);
        }
        let mut order: Vec<usize> = (0..fields).collect();
        let lost = |field: usize| {
            let [equal, close, partial, different] = scale.weights.fields[field].bits;
            equal.max(close).max(partial) - different
        };
        order.sort_by(|&a, &b| lost(b).total_cmp(&lost(a)));
        let lexical = (0..fields)
            .map(|field| index.lexical.iter().position(|lane| lane.field() == field))
            .collect();
        Self {
            index,
            scale,
            options,
            needed: single(needed) - SLACK,
            fields,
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
            lexical,
            order,
            searches: Vec::new(),
        }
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
                let value = (number & !INITIALS) as usize;
                number != NONE && value.is_multiple_of(stride) && values.first(value) == slot
            };
            let lexical = &self.index.lexical[position];
            let threshold = lane_threshold(threshold);
            let Some(join) = LexicalJoin::among(lexical, store, threshold, &filed) else {
                return 0.0;
            };
            let queries = (0..values.len()).step_by(values.len().div_ceil(SEARCHED).max(1));
            let searched = queries.len().max(1);
            let read: usize = queries
                .filter_map(|value| {
                    join.entries_read(lexical, &store.records()[values.first(value)])
                })
                .sum();
            ENTRY_COST * single_count(read) * single_count(stride) / single_count(searched)
        };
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
            let mut known = HashMap::<Box<[Look]>, u32>::new();
            let mut plans = Vec::with_capacity(range.len());
            let mut looks = Vec::with_capacity(self.fields + 1);
            for slot in range {
                looks.clear();
                looks.extend((0..self.fields).map(|field| self.look(slot, field)));
                let record = &self.index.store().records()[slot];
                looks.push(Look {
                    held: true,
                    equal: 0,
                    records: root_power(self.index.partition(record).len()),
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
        let mut known = HashMap::<Box<[Look]>, u32>::new();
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
        let value = (number & !INITIALS) as usize;
        #[allow(clippy::cast_possible_truncation)] // Weights are below 2^10 bits.
        let equal = (self.values[field].equal[value] * 2.0).ceil() as i16;
        Look {
            held: true,
            equal,
            records: root_power(self.values[field].records(value).len()),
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
        let mut order: Vec<usize> = (0..self.classes.held.len()).collect();
        order.sort_by(|&a, &b| self.classes.shares[b].total_cmp(&self.classes.shares[a]));
        for class in order {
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
        let pairs = power_of_root(looks[self.fields].records) * self.classes.shares[class];
        let held = (0..self.fields).filter(|&field| looks[field].held);
        // Above 0: at least the room of the report.
        let step = (self.needed - held.map(least).sum::<f32>()) / single_count(STEPS);
        let mut costs = [f32::INFINITY; STEPS];
        costs[0] = 0.0;
        // The levels read and the state before, by field and state.
        let mut from = vec![[(0u8, 0u8); STEPS]; self.fields];
        for field in 0..self.fields {
            let mut next = [f32::INFINITY; STEPS];
            let choices = self.choices(field, looks[field], pairs, searched[field], class);
            for &(levels, bits, cost) in choices.iter().flatten() {
                let used = steps((bits - least(field)).max(0.0) / step);
                for state in 0..STEPS.saturating_sub(used) {
                    let total = costs[state] + cost;
                    if total < next[state + used] {
                        next[state + used] = total;
                        #[allow(clippy::cast_possible_truncation)] // Below 128.
                        let before = state as u8;
                        from[field][state + used] = (levels, before);
                    }
                }
            }
            costs = next;
        }
        let mut state = (0..STEPS)
            .min_by(|&a, &b| costs[a].total_cmp(&costs[b]))
            .unwrap_or(0);
        for field in (0..self.fields).rev() {
            let (levels, before) = from[field][state];
            lanes[field] = levels;
            state = usize::from(before);
        }
    }

    /// What a record can read of a field: levels, the most bits a pair can
    /// have at the levels left out, and the cost of those read against
    /// `pairs` records of `class`. The levels of `searched` were already
    /// found, for another class.
    fn choices(
        &self,
        field: usize,
        look: Look,
        pairs: f32,
        searched: u8,
        class: usize,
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
        let expected = |level: Level| ALIKE_COST * single(chance[level as usize]) * pairs;
        let records = power_of_root(look.records);
        let mut levels = [
            (
                f32::from(look.equal) / 2.0,
                EQUAL,
                (records - 1.0) * self.classes.shares[class],
            ),
            (self.bits[field][1], CLOSE, expected(Level::Close)),
            (self.bits[field][2], PARTIAL, expected(Level::Partial)),
        ];
        levels.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        // A value is searched once for all the records that hold it.
        let [partial, close] = self.searches[field].map(|cost| cost / records);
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

    /// The pairs of records that hold one value of `field`, for the records
    /// that read it.
    fn equal_values(&self, field: usize, block: &Block) -> Result<Kept> {
        let values = &self.values[field];
        let reading = self.reading(field, Level::Equal);
        // A task reads short lists, or a part of a long one.
        let mut tasks: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let (mut first, mut held) = (0, 0);
        for value in 0..values.len() {
            let places = values.places(value);
            held += places.len();
            if places.len() > PART {
                tasks.push((first..value, 0..usize::MAX));
                let parts = places.clone().step_by(PART);
                tasks.extend(parts.map(|at| (value..value + 1, at..at + PART)));
            } else if held > PART {
                tasks.push((first..value + 1, 0..usize::MAX));
            } else {
                continue;
            }
            (first, held) = (value + 1, 0);
        }
        tasks.push((first..values.len(), 0..usize::MAX));
        crate::fold_queries(
            tasks,
            || Kept::new(self.options.limit),
            |mut kept, (held, part)| {
                for value in held {
                    let places = values.places(value);
                    if places.len() > 1 {
                        let rights = places.start.max(part.start)..places.end.min(part.end);
                        let lane = (Level::Equal, field);
                        self.scan((places, rights), lane, &reading, block, &mut kept)?;
                    }
                }
                Ok(kept)
            },
            Kept::merge,
        )
    }

    /// Whether the record at each place of the lists of `field` reads `level`
    /// against each class, one bit each.
    fn reading(&self, field: usize, level: Level) -> Vec<u8> {
        let slots = &self.values[field].slots;
        let classes = 0..self.classes.held.len();
        collect(slots.len(), |places| {
            let read = |&slot: &u32| {
                classes.clone().fold(0, |read, class| {
                    let lanes = self.lanes(slot as usize, class)[field];
                    read | (lanes >> level as u8 & 1) << class
                })
            };
            slots[places].iter().map(read).collect()
        })
    }

    /// The pairs of the records at the places `lefts` of the lists of
    /// `field`, for those that read `level` as `reading` says, with the later
    /// records at the places `rights`.
    fn scan(
        &self,
        (lefts, rights): (Range<usize>, Range<usize>),
        (level, field): (Level, usize),
        reading: &[u8],
        block: &Block,
        kept: &mut Kept,
    ) -> Result<()> {
        let any = reading[lefts.clone()]
            .iter()
            .fold(0, |any, read| any | read);
        if any == 0 {
            return Ok(());
        }
        let slots = &self.values[field].slots;
        for (class, places) in self.classes.split(slots, rights) {
            if any >> class & 1 == 0 {
                continue;
            }
            for left in lefts.clone() {
                if reading[left] >> class & 1 == 0 {
                    continue;
                }
                let left = slots[left] as usize;
                let later = after(&slots[places.clone()], left);
                if later.len() < SHORT {
                    kept.scored += later.len();
                    for &right in later {
                        self.weigh(left, right as usize, (level, field), kept)?;
                    }
                    continue;
                }
                let first = places.end - later.len();
                for at in (first..places.end).step_by(BATCH) {
                    let rights = &slots[at..(at + BATCH).min(places.end)];
                    kept.scored += rights.len();
                    let mut reach = self.may_reach_block(left, block, at, (level, field));
                    while reach != 0 {
                        let place = reach.trailing_zeros() as usize;
                        reach &= reach - 1;
                        if let Some(&right) = rights.get(place) {
                            self.weigh(left, right as usize, (level, field), kept)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// What the lists of `lane` are compared by, with a batch of nothing after
    /// the last. The texts of `lane` itself are not: a list says how alike
    /// they are.
    fn block(&self, lane: usize) -> Block {
        use rayon::prelude::*;
        let slots = self.values[lane].slots.as_slice();
        let number = |field: usize| move |&slot: &u32| self.numbers(slot as usize)[field];
        let numbers = |field: usize| {
            let mut numbers: Vec<u32> = if rayon::current_thread_index().is_some() {
                slots.par_iter().map(number(field)).collect()
            } else {
                slots.iter().map(number(field)).collect()
            };
            numbers.extend([NONE; BATCH]);
            numbers
        };
        let texts = |(field, position): (usize, &Option<usize>)| {
            let position = position.filter(|_| field != lane)?;
            Some(self.index.lexical[position].block(slots))
        };
        Block {
            numbers: (0..self.fields).map(numbers).collect(),
            texts: self.lexical.iter().enumerate().map(texts).collect(),
        }
    }

    /// The first bound of [`Self::may_reach`] and most of the second, for the
    /// [`BATCH`] records of `block` from `first`: one bit each, in order. The
    /// places after the last record are to be ignored.
    fn may_reach_block(
        &self,
        left: usize,
        block: &Block,
        first: usize,
        (level, lane): (Level, usize),
    ) -> u32 {
        let numbers = self.numbers(left);
        // The most each field gives with any record.
        let alike = |field: usize| {
            let bits = &self.bits[field];
            match (field == lane, self.lexical[field]) {
                (true, _) if level != Level::Equal => bits[level as usize],
                (_, Some(_)) => bits[1].max(bits[2]).max(bits[3]),
                (_, None) => bits[3],
            }
        };
        let equal = |field: usize| self.values[field].equal[(numbers[field] & !INITIALS) as usize];
        let highest = |field: usize| equal(field).max(alike(field)).max(0.0);
        let held = |&field: &usize| numbers[field] != NONE;
        let start: f32 = (0..self.fields).filter(held).map(highest).sum();
        let mut most = [start; BATCH];
        let mut reach = 0;
        for &field in self.order.iter().filter(|&field| held(field)) {
            let number = numbers[field];
            let (highest, equal, alike) = (highest(field), equal(field), alike(field));
            let others = &block.numbers[field][first..first + BATCH];
            let mut close = [true; BATCH];
            if field != lane
                && let (Some(position), Some(texts)) = (self.lexical[field], &block.texts[field])
            {
                let threshold = lane_threshold(PARTIAL_SIMILARITY);
                let index = &self.index.lexical[position];
                close = index.may_reach_block(left, texts, first, threshold);
            }
            let different = self.bits[field][3];
            for ((most, &other), &close) in most.iter_mut().zip(others).zip(&close) {
                let unknown = close || (number | other) & INITIALS != 0;
                let mut bits = if unknown { alike } else { different };
                bits = if other == number { equal } else { bits };
                bits = if other == NONE { 0.0 } else { bits };
                *most += bits - highest;
            }
            reach = 0;
            for (place, &most) in most.iter().enumerate() {
                reach |= u32::from(most >= self.needed) << place;
            }
            if reach == 0 {
                break;
            }
        }
        reach
    }

    /// The pairs of records whose values of `field` are close or partly
    /// alike, for the records that read such likenesses.
    fn alike_values(&self, field: usize, position: usize, block: &Block) -> Result<Kept> {
        let values = &self.values[field];
        let reading = [Level::Close, Level::Partial].map(|level| self.reading(field, level));
        let wanted = |value: usize| {
            let read =
                |reading: &Vec<u8>| reading[values.places(value)].iter().any(|&read| read != 0);
            [read(&reading[0]), read(&reading[1])]
        };
        // The values that read partial likenesses find the close ones too.
        let (mut partial, mut close) = (Vec::new(), Vec::new());
        #[allow(clippy::cast_possible_truncation)] // Fewer values than slots.
        for value in 0..values.len() as u32 {
            match wanted(value as usize) {
                [_, true] => partial.push(value),
                [true, false] => close.push(value),
                [false, false] => {}
            }
        }
        // When most values are searched, each finds the later ones only, for
        // both.
        let both = partial.len() > values.len() / 2;
        if both {
            #[allow(clippy::cast_possible_truncation)]
            partial.splice(.., 0..values.len() as u32);
            close.clear();
        }
        let mut kept = Kept::new(self.options.limit);
        for (queries, threshold) in [(partial, PARTIAL_SIMILARITY), (close, CLOSE_SIMILARITY)] {
            if queries.is_empty() {
                continue;
            }
            let store = self.index.store();
            let threshold = lane_threshold(threshold);
            let lexical = &self.index.lexical[position];
            let filed = |slot: usize| {
                let number = self.numbers(slot)[field];
                number != NONE && values.first((number & !INITIALS) as usize) == slot
            };
            let join = LexicalJoin::among(lexical, store, threshold, &filed);
            let tasks = queries.chunks(TASK / 4).map(<[u32]>::to_vec).collect();
            kept = kept.merge(crate::fold_queries(
                tasks,
                || Kept::new(self.options.limit),
                |mut kept, queries: Vec<u32>| {
                    for value in queries {
                        let own = values.places(value as usize);
                        let search = (join.as_ref(), threshold, both);
                        for (other, level) in self.alike(field, position, value, search)? {
                            let others = values.places(other as usize);
                            let reading = &reading[usize::from(level == Level::Partial)];
                            let pair = (own.clone(), others.clone());
                            self.scan(pair, (level, field), reading, block, &mut kept)?;
                            if both {
                                let pair = (others, own.clone());
                                self.scan(pair, (level, field), reading, block, &mut kept)?;
                            }
                        }
                    }
                    Ok(kept)
                },
                Kept::merge,
            )?);
        }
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
        (join, threshold, later): (Option<&LexicalJoin>, f32, bool),
    ) -> Result<Vec<(u32, Level)>> {
        let values = &self.values[field];
        let store = self.index.store();
        let records = store.records();
        let first = values.first(value as usize);
        let query = &records[first];
        let lexical = &self.index.lexical[position];
        let (every, from) = (usize::MAX, if later { first + 1 } else { 0 });
        let found = match join.and_then(|join| {
            join.search_from(lexical, store, (query, Some(first)), threshold, every, from)
        }) {
            Some(found) => found,
            None => lexical.search_from(store, query, threshold, every, from)?,
        };
        let number = |slot: usize| self.numbers(slot)[field];
        let mut others: Vec<u32> = found
            .matches
            .iter()
            .map(|found| number(found.slot))
            .collect();
        for acronyms in self
            .index
            .acronyms
            .iter()
            .filter(|lane| lane.field() == field)
        {
            for slots in acronyms.lists(store, query) {
                others.extend(slots.iter().map(|&slot| number(slot as usize)));
            }
        }
        // A removed record has no number.
        others.retain(|&other| other != NONE);
        for other in &mut others {
            *other &= !INITIALS;
        }
        others.retain(|&other| other != value && (!later || values.first(other as usize) > first));
        others.sort_unstable();
        others.dedup();
        let described = &self.index.schema().fields()[field];
        Ok(others
            .into_iter()
            .filter_map(|other| {
                // Not that of the search alone: distinct words lower it.
                let similarity = field_similarity(
                    described,
                    &query.fields()[field],
                    &records[values.first(other as usize)].fields()[field],
                )?;
                let level = Level::of(similarity, || false);
                (level != Level::Different && similarity >= threshold).then_some((other, level))
            })
            .collect())
    }

    /// Keeps the pair if it reaches the minimum and no earlier lane of `left`
    /// proposes it; `lane` is the one that does.
    fn weigh(
        &self,
        left: usize,
        right: usize,
        (level, lane): (Level, usize),
        kept: &mut Kept,
    ) -> Result<()> {
        if !self.may_reach(left, right, (level, lane)) {
            return Ok(());
        }
        let weight = self.scale.weight(self.index, left, right)?;
        if self.scale.weights.probability(weight) < self.options.min_probability {
            return Ok(());
        }
        let Some(score) = self.index.pair_score(left, right)? else {
            return Ok(());
        };
        if self.first_lane(left, right)? == Some((level != Level::Equal, lane)) {
            kept.keep(Ranked {
                weight,
                left,
                right,
                score,
            });
        }
        Ok(())
    }

    /// The first lane of `left` that proposes `right`: equal values field by
    /// field, then alike ones.
    fn first_lane(&self, left: usize, right: usize) -> Result<Option<(bool, usize)>> {
        let mut first: Option<(bool, usize)> = None;
        let lanes = self.lanes(left, usize::from(self.classes.of[right]));
        self.index
            .similarities(left, right, &mut |field, similarity| {
                let Some(similarity) = similarity else {
                    return;
                };
                let level = super::level(self.index, field, left, right, similarity);
                let read = lanes[field] & 1 << level as u8 != 0;
                let lane = (level != Level::Equal, field);
                if read && level != Level::Different && first.is_none_or(|found| lane < found) {
                    first = Some(lane);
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
                self.values[field].equal[(x & !INITIALS) as usize]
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
        for (field, (&x, &y)) in a.iter().zip(b).enumerate() {
            let Some(position) = self.lexical[field] else {
                continue;
            };
            if x == y || x == NONE || y == NONE || field == lane || (x | y) & INITIALS != 0 {
                continue;
            }
            let threshold = lane_threshold(PARTIAL_SIMILARITY);
            if !self.index.lexical[position].may_reach(left, right, threshold) {
                let bits = &self.bits[field];
                most += bits[3] - bits[1].max(bits[2]).max(bits[3]);
                if most < self.needed {
                    return false;
                }
            }
        }
        true
    }
}

/// The slots after `slot`, in a list in order.
fn after(slots: &[u32], slot: usize) -> &[u32] {
    &slots[slots.partition_point(|&other| other as usize <= slot)..]
}

#[allow(clippy::cast_precision_loss)] // An estimate, or a small count.
fn single_count(count: usize) -> f32 {
    count as f32
}

/// The keys of `numbered` by number, from 0 without a gap.
fn in_order(numbered: HashMap<Box<[Look]>, u32>) -> Vec<Box<[Look]>> {
    let mut keys = vec![Box::default(); numbered.len()];
    for (key, number) in numbered {
        keys[number as usize] = key;
    }
    keys
}

/// The largest power of the square root of two that is at most `count`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn root_power(count: usize) -> u8 {
    (single_count(count.max(1)).log2() * 2.0) as u8
}

fn power_of_root(power: u8) -> f32 {
    (f32::from(power) / 2.0).exp2()
}

/// The steps that hold `bits`, at most [`STEPS`].
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn steps(bits: f32) -> usize {
    (bits.max(0.0).ceil() as usize).min(STEPS)
}
