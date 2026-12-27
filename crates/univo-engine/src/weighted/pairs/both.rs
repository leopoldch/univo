//! Long lists of equal or alike values, read through a second field.
//!
//! The persons of one city are too many to be compared with each other, and
//! sharing that city is not enough: what a pair still needs must come from the
//! other fields. A record therefore chooses among them as it chose its lanes
//! ([`Report::second`]), and reads only the persons of its city that also hold
//! its surname, one alike it, its date of birth... The values alike each one
//! are known by then ([`Alike`](super::Alike)), so those persons are looked up,
//! not searched. Where they are not, a join of each field within the long lists
//! finds them, if it reads few of the others.
//!
//! Lists of a value grow with the records, and so does what a record reads of
//! them; what it reads of two fields at once grows far more slowly.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::OnceLock;

use univo_core::{Level, PARTIAL_SIMILARITY, Result};

use crate::lexical::join::LexicalJoin;
use crate::order::sort_few;
use crate::search::lane_threshold;

use super::{
    CLOSE, ENTRY_COST, EQUAL, Kept, List, NONE, PARTIAL, Report, VALUE, single, single_count,
};

/// Records of one value and class from which a second field may be read.
const LONG: usize = 512;
/// Cost of looking a value up in a list, and of a pair found that way, a pair
/// of a list read in order being 1.
const LOOKED_UP: f32 = 4.0;
const FOUND: f32 = 40.0;
/// Cost of searching a join of the records of each list, entries aside.
const SEARCHED: f32 = 500.0;
/// Share of a list that such a search may read at most.
const SELECTIVE: f32 = 0.1;
/// Cost of building such a join, for each record of the lists.
const BUILT: f32 = 80.0;
/// Records of the long lists, at most, that tell what each join would spare.
const ASKED: usize = 512;
/// Records of a value read one by one, rather than looked up in a list.
const FEW: usize = 32;
/// Records of the list for which the levels to read are chosen.
const TYPICAL: f32 = 4_096.0;

/// The records of a list by their value of another field.
struct Runs {
    /// By value, then in order.
    slots: Vec<u32>,
    /// Each value, where its records start in `slots`, and the end.
    values: Vec<(u32, u32)>,
    /// The place of each value in `values`, at one told by the value or at the
    /// first free one after it: that of the end. At least half are free.
    table: Vec<u32>,
}

impl Runs {
    /// `value` gives the number of each slot, [`NONE`] to leave it out.
    fn new(slots: &[u32], value: impl Fn(u32) -> u32) -> Self {
        let keyed = slots.iter().map(|&slot| (value(slot), slot));
        let mut keyed: Vec<(u32, u32)> = keyed.filter(|&(value, _)| value != NONE).collect();
        keyed.sort_unstable();
        let distinct = keyed.chunk_by(|a, b| a.0 == b.0).count();
        let mut values = Vec::with_capacity(distinct + 1);
        // Fewer than the slots.
        #[allow(clippy::cast_possible_truncation)]
        for (place, &(value, _)) in keyed.iter().enumerate() {
            if values.last().is_none_or(|&(last, _)| last != value) {
                values.push((value, place as u32));
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        values.push((NONE, keyed.len() as u32));
        #[allow(clippy::cast_possible_truncation)]
        let mut runs = Self {
            slots: keyed.into_iter().map(|(_, slot)| slot).collect(),
            table: vec![distinct as u32; (distinct * 2).next_power_of_two()],
            values,
        };
        #[allow(clippy::cast_possible_truncation)]
        for run in 0..distinct {
            let place = runs.place(runs.values[run].0);
            runs.table[place] = run as u32;
        }
        runs
    }

    /// Where `value` is in the table, or would be.
    fn place(&self, value: u32) -> usize {
        let last = self.table.len() - 1;
        // The high bits of the product are the well mixed ones.
        let mut place = (value.wrapping_mul(0x9e37_79b1) >> 7) as usize & last;
        loop {
            let found = self.values[self.table[place] as usize].0;
            if found == value || found == NONE {
                return place;
            }
            place = (place + 1) & last;
        }
    }

    /// The records that hold `value`, in order.
    fn of(&self, value: u32) -> &[u32] {
        let run = self.table[self.place(value)] as usize;
        match self.values.get(run..run + 2) {
            Some(ends) => &self.slots[ends[0].1 as usize..ends[1].1 as usize],
            None => &[],
        }
    }
}

/// When lists are read through a second field: other values than those by
/// default are for tests.
#[derive(Debug, Clone, Copy)]
pub(super) struct Through {
    /// Records from which a list may be.
    pub(super) least: usize,
    /// What it costs, 1 being the estimate.
    pub(super) cost: f32,
    /// Share of a list that the search of a join may read at most.
    pub(super) selective: f32,
    /// What building such a join costs for each record.
    pub(super) built: f32,
}

impl Default for Through {
    fn default() -> Self {
        Self {
            least: LONG,
            cost: 1.0,
            selective: SELECTIVE,
            built: BUILT,
        }
    }
}

/// The long lists of one field.
pub(super) struct Long {
    /// For each list, by its first place, its records by their value of each
    /// other field, once a record asks for them.
    lists: HashMap<usize, Vec<OnceLock<Runs>>>,
    /// For each other field whose alike values are not all known, a join of
    /// the records of each value.
    joins: Vec<Option<LexicalJoin>>,
}

#[cfg(test)]
impl Long {
    /// How many fields are joined.
    pub(super) fn joined(&self) -> usize {
        self.joins.iter().flatten().count()
    }
}

/// How a record reads the lists of a level and class through second fields.
struct Second {
    /// The levels it reads of each field.
    lanes: Vec<u8>,
    /// What that costs, for any list and for each record of it.
    cost: (f32, f32),
}

impl Report<'_> {
    /// The lists of `lane` that are long enough to be read through a second
    /// field.
    pub(super) fn long(&self, lane: usize) -> Long {
        let values = &self.values[lane];
        let each =
            (0..values.len()).filter(|&value| values.places(value).len() >= self.through.least);
        let lists = each.flat_map(|value| self.classes.split(&values.slots, values.places(value)));
        let lists: Vec<Range<usize>> = lists
            .filter(|(_, places)| places.len() >= self.through.least)
            .map(|(_, places)| places)
            .collect();
        let joins = if lists.is_empty() {
            Vec::new()
        } else {
            self.joins_within(lane)
        };
        let unread = |places: Range<usize>| {
            let runs = std::iter::repeat_with(OnceLock::new);
            (places.start, runs.take(self.fields).collect())
        };
        let lists = lists.into_iter().map(unread).collect();
        Long { lists, joins }
    }

    /// The number of the value of `field` at `slot`, or [`NONE`].
    fn value(&self, slot: usize, field: usize) -> u32 {
        match self.numbers(slot)[field] {
            NONE => NONE,
            number => number & VALUE,
        }
    }

    /// The joins of [`Long`], from a partial likeness: of the fields where one
    /// is expected to find few records of a list, and to spare more than it
    /// costs to build.
    fn joins_within(&self, lane: usize) -> Vec<Option<LexicalJoin>> {
        let values = &self.values[lane];
        let store = self.index.store();
        let filed = |slot: usize| match self.value(slot, lane) {
            NONE => false,
            value => values.places(value as usize).len() >= self.through.least,
        };
        let selective = |field: usize| {
            let read = self.searches[field][0] / ENTRY_COST;
            let most = self.through.selective * single_count(self.values[field].len());
            let few = read > 0.0 && read <= most;
            field != lane && self.lexical[field].is_some() && !self.alike[field].complete && few
        };
        let selective: Vec<bool> = (0..self.fields).map(selective).collect();
        let worth = self.worth_joining(lane, &selective);
        let join = |field: usize| {
            let position = self.lexical[field].filter(|_| worth[field])?;
            let lexical = &self.index.lexical[position];
            let groups = (0..store.len()).map(|slot| self.value(slot, lane));
            let threshold = lane_threshold(PARTIAL_SIMILARITY);
            LexicalJoin::within(lexical, store, threshold, &filed, groups.collect())
        };
        (0..self.fields).map(join).collect()
    }

    /// Which of the joins that `may` be built spare more than they cost, by
    /// what some records of the long lists of `lane` would read. They leave one
    /// at a time, the least useful first: one of two that spare the same stays.
    pub(super) fn worth_joining(&self, lane: usize, may: &[bool]) -> Vec<bool> {
        let mut worth = may.to_vec();
        if self.through.built <= 0.0 || !may.contains(&true) {
            return worth;
        }
        let values = &self.values[lane];
        let long =
            (0..values.len()).filter(|&value| values.places(value).len() >= self.through.least);
        let long: Vec<Range<usize>> = long.map(|value| values.places(value)).collect();
        let records: usize = long.iter().map(ExactSizeIterator::len).sum();
        let stride = records.div_ceil(ASKED).max(1);
        // Each record, with the class and the length of a list it reads.
        let mut sample = Vec::new();
        let mut next = 0;
        for places in long {
            let lists: Vec<_> = self.classes.split(&values.slots, places.clone()).collect();
            while next < places.len() {
                let left = values.slots[places.start + next] as usize;
                next += stride;
                let read = lists.iter().filter(|(class, list)| {
                    let reads = self.lanes(left, *class)[lane] & EQUAL != 0;
                    reads && list.len() >= self.through.least
                });
                sample.extend(read.map(|(class, list)| (left, *class, list.len())));
            }
            next -= places.len();
        }
        let built = self.through.built * single_count(records) / single_count(stride);
        let none = self.expected((lane, &vec![false; may.len()]), &sample);
        let mut with = self.expected((lane, &worth), &sample);
        loop {
            let mut least = None;
            for field in (0..self.fields).filter(|&field| may[field]) {
                if !std::mem::replace(&mut worth[field], false) {
                    continue;
                }
                let without = self.expected((lane, &worth), &sample);
                worth[field] = true;
                if least.is_none_or(|(_, least)| without < least) {
                    least = Some((field, without));
                }
            }
            match least {
                Some((field, without)) if without - with <= built => {
                    worth[field] = false;
                    with = without;
                }
                _ => break,
            }
        }
        let joins = worth.iter().filter(|&&worth| worth).count();
        if with + built * single_count(joins) >= none {
            worth.fill(false);
        }
        worth
    }

    /// What the records of `sample` are expected to read of the lists of
    /// `lane` that they come with, given the fields `joined` there.
    fn expected(&self, (lane, joined): (usize, &[bool]), sample: &[(usize, usize, usize)]) -> f32 {
        let mut levels = Vec::new();
        let read = sample.iter().map(|&(left, class, listed)| {
            let listed = single_count(listed);
            let second = self.second(left, (lane, Level::Equal, class), joined, &mut levels);
            second.map_or(listed / 2.0, |Second { cost, .. }| {
                (listed / 2.0).min((cost.0 + cost.1 * listed) * self.through.cost)
            })
        });
        read.sum()
    }

    /// The pairs of the records at the places `lefts` of the lists of `lane`
    /// with those of its long `lists`, for the ones that read them faster
    /// through a second field. Gives which lists each has read, one after the
    /// other.
    pub(super) fn read_long(
        &self,
        lane: usize,
        lefts: Range<usize>,
        lists: &[List],
        reading: &[Vec<u16>; 3],
        long: &Long,
        kept: &mut Kept,
    ) -> Result<Vec<bool>> {
        let runs = lists.iter().map(|list| long.lists.get(&list.places.start));
        let runs: Vec<Option<&Vec<OnceLock<Runs>>>> = runs.collect();
        if runs.iter().all(Option::is_none) {
            return Ok(Vec::new());
        }
        let joined: Vec<bool> = long.joins.iter().map(Option::is_some).collect();
        let mut done = vec![false; lefts.len() * lists.len()];
        let mut levels = Vec::new();
        for (place, done) in lefts.zip(done.chunks_exact_mut(lists.len())) {
            let left = self.values[lane].slots[place] as usize;
            // Lists of a level and class come one after the other, or nearly.
            let mut seconds: Vec<((u8, usize), Option<Second>)> = Vec::new();
            for ((list, runs), done) in lists.iter().zip(&runs).zip(done) {
                let level = list.level as u8;
                let read = reading[usize::from(level)][place] >> list.class & 1 == 1;
                let Some(runs) = runs.filter(|_| read) else {
                    continue;
                };
                let key = (level, list.class);
                let known = seconds.iter().position(|&(of, _)| of == key);
                let known = known.unwrap_or_else(|| {
                    let of = (lane, list.level, list.class);
                    let second = self.second(left, of, &joined, &mut levels);
                    seconds.push((key, second));
                    seconds.len() - 1
                });
                let Some(second) = &seconds[known].1 else {
                    continue;
                };
                let listed = single_count(list.places.len());
                let cost = second.cost.0 + second.cost.1 * listed;
                if cost * self.through.cost < listed / 2.0 {
                    self.read_both((left, lane), list, (runs, &long.joins), &second.lanes, kept)?;
                    *done = true;
                }
            }
        }
        Ok(done)
    }

    /// The pairs of the record at `left` with those of a `list` of `lane` that
    /// agree on a second field, at a level of `lanes`.
    fn read_both(
        &self,
        (left, lane): (usize, usize),
        list: &List,
        (runs, joins): (&[OnceLock<Runs>], &[Option<LexicalJoin>]),
        lanes: &[u8],
        kept: &mut Kept,
    ) -> Result<()> {
        let own = usize::from(self.classes.of[left]);
        let slots = &self.values[lane].slots;
        let runs = |field: usize| {
            runs[field].get_or_init(|| {
                let value = |slot: u32| self.value(slot as usize, field);
                Runs::new(&slots[list.places.clone()], value)
            })
        };
        let mut weigh = |field: usize, rights: &[u32]| {
            let paired = self.paired(rights, 0..rights.len(), left, list.class < own);
            let later = &rights[paired];
            kept.scored += later.len();
            for &right in later {
                let second = Some((field, lanes));
                self.weigh(left, right as usize, (list.level, lane), second, kept)?;
            }
            Ok(())
        };
        for (field, &read) in lanes.iter().enumerate().filter(|&(_, &read)| read != 0) {
            let value = self.value(left, field);
            let holding = self.values[field].records(value as usize);
            if read & EQUAL != 0 && holding.len() > FEW {
                weigh(field, runs(field).of(value))?;
            } else if read & EQUAL != 0 {
                let group = self.value(slots[list.places.start] as usize, lane);
                let mut few = [0; FEW];
                let mut held = 0;
                for &right in holding {
                    let class = usize::from(self.classes.of[right as usize]);
                    if class == list.class && self.value(right as usize, lane) == group {
                        few[held] = right;
                        held += 1;
                    }
                }
                weigh(field, &few[..held])?;
            }
            if read & (CLOSE | PARTIAL) == 0 {
                continue;
            }
            if let Some(join) = joins[field].as_ref().filter(|_| !self.knows(field, value)) {
                weigh(field, &self.search_list((left, lane, field), list, join))?;
                continue;
            }
            for (other, level) in self.alike[field].of(value as usize) {
                if read >> level as u8 & 1 == 1 {
                    weigh(field, runs(field).of(other))?;
                }
            }
        }
        Ok(())
    }

    /// The records of a `list` of `lane` that may hold a value of `field`
    /// alike that of the record at `left`, not an equal one, in order.
    fn search_list(
        &self,
        (left, lane, field): (usize, usize, usize),
        list: &List,
        join: &LexicalJoin,
    ) -> Vec<u32> {
        let store = self.index.store();
        let query = store.record(left);
        let group = self.value(self.values[lane].slots[list.places.start] as usize, lane);
        let mut others = Vec::new();
        if let Some(position) = self.lexical[field] {
            others = join.candidates_within(&self.index.lexical[position], query, group);
        }
        let lanes = self.index.acronyms.iter();
        let lists = lanes.filter(|lane| lane.field() == field);
        let joined = others.len();
        others.extend(
            lists
                .flat_map(|acronyms| acronyms.lists(store, query))
                .flatten(),
        );
        let contained = self.index.contained()[field].lists(self.index, (left, field));
        others.extend(contained.into_iter().flatten());
        if others.len() > joined {
            others.sort_unstable();
            others.dedup();
        }
        let value = self.value(left, field);
        others.retain(|&right| {
            let right = right as usize;
            self.value(right, lane) == group
                && self.value(right, field) != value
                && usize::from(self.classes.of[right]) == list.class
        });
        others
    }

    /// Whether all the values of `field` alike `value` are known.
    fn knows(&self, field: usize, value: u32) -> bool {
        self.known(field, value) == Some(Level::Partial)
    }

    /// The level from which the values of `field` alike `value` are known.
    fn known(&self, field: usize, value: u32) -> Option<Level> {
        let known = self.alike[field].known.get(value as usize);
        known.copied().flatten()
    }

    /// The levels of the other fields that the record at `left` reads of the
    /// records of `class` listed at `level` of `lane`: those left out add up
    /// to less than a pair still needs. `None` when nothing will do but the
    /// whole list.
    ///
    /// The most expensive levels are left out first, as long as there is room.
    /// A pair that an earlier lane reads is found there: its level is left out
    /// for nothing.
    fn second(
        &self,
        left: usize,
        (lane, level, class): (usize, Level, usize),
        joined: &[bool],
        levels: &mut Vec<Choice>,
    ) -> Option<Second> {
        let numbers = self.numbers(left);
        let first = self.lanes(left, class);
        let records = single_count(self.classes.of.len());
        let mut room = self.needed
            - match level {
                Level::Equal => self.values[lane].equal[self.value(left, lane) as usize],
                _ => self.bits[lane][level as usize],
            };
        let mut lanes = vec![0; self.fields];
        levels.clear();
        for field in 0..self.fields {
            if field == lane || numbers[field] == NONE {
                continue;
            }
            let value = self.value(left, field);
            let bits = &self.bits[field];
            // What the field gives when it was read and proposed nothing.
            let held = field < 64 && self.classes.held[class] >> field & 1 == 1;
            let least = if held { bits[3] } else { bits[3].max(0.0) };
            room -= least;
            let earlier = self.ranks[field] < self.ranks[lane];
            let elsewhere = |level: u8| earlier && first[field] & level != 0;
            let others = &self.values[field];
            let start = levels.len();
            let mut left_out = 0.0f32;
            if !elsewhere(EQUAL) {
                let share = single_count(others.places(value as usize).len()) / records;
                levels.push(Choice {
                    cost: (LOOKED_UP, FOUND * share),
                    more: (others.equal[value as usize] - least).max(0.0),
                    field,
                    level: EQUAL,
                });
            }
            if self.lexical[field].is_some() {
                let joined = joined[field] && !self.knows(field, value);
                // Either level pays half of what finds both.
                let search = if joined {
                    let share = self.searches[field][0] / single_count(others.len());
                    (SEARCHED / 2.0, share / 2.0)
                } else {
                    let count = self.alike[field].count(value as usize);
                    (single_count(count) * LOOKED_UP / 2.0, 0.0)
                };
                let known = if joined {
                    Some(Level::Partial)
                } else {
                    self.known(field, value)
                };
                let chance = &self.scale.weights.fields[field].u;
                for (level, bit) in [(Level::Close, CLOSE), (Level::Partial, PARTIAL)] {
                    let more = (bits[level as usize] - least).max(0.0);
                    if elsewhere(bit) {
                        continue;
                    }
                    if known.is_none_or(|known| level as u8 > known as u8) {
                        left_out = left_out.max(more);
                        continue;
                    }
                    let found = FOUND * single(chance[level as usize]);
                    levels.push(Choice {
                        cost: (search.0, search.1 + found),
                        more,
                        field,
                        level: bit,
                    });
                }
            }
            room -= left_out;
            // A level that weighs no more than what is left out is free.
            for choice in &mut levels[start..] {
                lanes[field] |= choice.level;
                choice.more = (choice.more - left_out).max(0.0);
            }
        }
        if room <= 0.0 {
            return None;
        }
        let price = |choice: &Choice| choice.cost.0 + choice.cost.1 * TYPICAL;
        sort_few(levels, |a, b| price(b).total_cmp(&price(a)).is_lt());
        let mut cost = (0.0, 0.0);
        for at in 0..levels.len() {
            let (choice, rest) = levels[at..].split_first_mut()?;
            if choice.more < room {
                room -= choice.more;
                lanes[choice.field] &= !choice.level;
                for other in rest.iter_mut().filter(|other| other.field == choice.field) {
                    other.more = (other.more - choice.more).max(0.0);
                }
            } else {
                cost.0 += choice.cost.0;
                cost.1 += choice.cost.1;
            }
        }
        Some(Second { lanes, cost })
    }
}

/// A level that a record may read of a second field, or leave out.
struct Choice {
    /// What reading it costs, for any list and for each record of it.
    cost: (f32, f32),
    /// Bits that leaving it out adds to those already left out.
    more: f32,
    field: usize,
    level: u8,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_holds_the_records_of_a_value_in_order() {
        let value = |slot: u32| {
            if slot.is_multiple_of(5) {
                NONE
            } else {
                slot * 37 % 101
            }
        };
        let slots: Vec<u32> = (0..3_000).filter(|slot| slot % 3 != 0).collect();
        let runs = Runs::new(&slots, value);
        for wanted in 0..120 {
            let expected = slots.iter().copied().filter(|&slot| value(slot) == wanted);
            assert_eq!(runs.of(wanted), expected.collect::<Vec<_>>());
        }
        assert_eq!(Runs::new(&[], value).of(3), [0u32; 0]);
    }
}
