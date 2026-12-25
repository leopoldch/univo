//! Proposed entities over the records of an index: records that the pairs
//! found make probably one thing, grouped so that one wrong pair does not
//! join two of several records. Entities are proposed for review: nothing is merged.
//!
//! A link is a pair of records that the weights learned from the index
//! ([`crate::weighted`]) give at least the minimum probability. Following
//! every link, records joined by any chain of links are one entity, and one
//! wrong link joins two entities whole: between two of ten records, it adds
//! a hundred wrong pairs. Here two groups of records become one only when
//! enough of the pairs across them are links:
//!
//! 1. **Order.** A link is corroborated when its two records are both
//!    linked to a third, or when one of them has no other link.
//!    Corroborated links are read first, then the others, each heaviest
//!    first, then by slots.
//! 2. **Cores.** Reading the links in that order, two groups become one
//!    when every pair across them is a link.
//! 3. **Joins.** Reading them again, two groups become one when at least
//!    `min_completeness` of the pairs across them are links.
//! 4. **Places.** Each record goes to the group it has the most links
//!    with, when that is more than in its own and at least
//!    `min_completeness` of that group, and when its own group stays in one
//!    piece and as complete without it.
//!
//! A pair that is not a link was below the minimum probability or never a
//! candidate: it is one pair without support, which lowers the share and
//! forbids nothing by itself. A veto forbids: two groups with a veto across
//! them never join, and no record is placed with one it has a veto with.
//!
//! Every entity is in one piece by its links, at least `min_completeness`
//! of its pairs are links, it holds at most `max_entity_size` records, all
//! of one partition, and no two of them have a veto. The links whose
//! records ended in different entities are counted and the heaviest are
//! returned: a transitive closure would have followed them.
//!
//! The strategy, those it was compared with and what was measured are in
//! `benchmarks/spikes/entity-resolution`; `docs/design/entities.md` says
//! what an entity is and is not.

use std::collections::HashMap;

use univo_core::{Conflict, Error, FieldKind, Fit, Result, Weights, vetoed};

use crate::SearchIndex;
use crate::weighted::{Ranked, WeightedMatch, WeightedOptions};

/// Passes in which records are placed where they have the most links: they
/// end when no record moves, and here at the latest.
const PLACING_PASSES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EntityOptions {
    /// Pairs at least this probable are links; `0 < min_probability ≤ 1`.
    pub min_probability: f64,
    /// Share of the pairs across two groups that must be links to join
    /// them, and so of the pairs of an entity; `0 < min_completeness ≤ 1`.
    pub min_completeness: f64,
    /// Largest entity, in records.
    pub max_entity_size: usize,
    /// Most links kept in memory while resolving.
    pub max_pairs: usize,
    /// Most links left unfollowed that are explained, the heaviest.
    pub limit: usize,
    /// Work limit of each candidate lane, as in search.
    pub max_entries: usize,
    /// Score every record of each partition instead of candidate lanes.
    pub exhaustive: bool,
    /// Scan budgets of the underlying all-pairs search, as in `find`: the
    /// admissible pairs when exhaustive, the semantic comparisons otherwise.
    pub max_exhaustive_pairs: usize,
    pub max_semantic_comparisons: usize,
}

/// Records proposed as one entity.
#[derive(Debug, Clone, PartialEq)]
pub struct Entity {
    /// Slots, in increasing order.
    pub members: Vec<usize>,
    /// Share of its pairs that are links: 1 when every pair is one.
    pub completeness: f64,
    /// The probability of its weakest link.
    pub min_probability: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntityReport {
    /// Entities of two or more records, ordered by first slot.
    pub entities: Vec<Entity>,
    /// The heaviest links whose records ended in different entities, at
    /// most the limit: heaviest first, then by slots.
    pub split: Vec<WeightedMatch>,
    /// Links: the pairs reaching the minimum probability.
    pub qualifying_pairs: usize,
    /// Links whose records ended in different entities or in none.
    pub split_pairs: usize,
    /// Pairs the candidate search scored.
    pub candidates: usize,
    /// A candidate lane reached its work limit: links may be missing.
    pub candidate_truncated: bool,
    /// Approximate retrieval was used: links may be missing.
    pub approximate: bool,
    pub weights: Weights,
    pub fit: Fit,
}

impl SearchIndex {
    /// Proposed entities of the active records.
    ///
    /// The links are found as by [`Self::find_weighted`], in parallel
    /// inside a Rayon pool, and the entities are built from them on the
    /// calling thread: the report does not depend on the number of threads.
    ///
    /// # Errors
    ///
    /// Returns `parameter.invalid_option` unless `0 < min_completeness ≤ 1`,
    /// `parameter.threshold` unless `0 < min_probability ≤ 1`, the scan
    /// budget errors of `find` before any scoring, `limit.entity_pairs` when
    /// more than `max_pairs` pairs reach the minimum probability, and the
    /// search's errors.
    pub fn entities(&self, options: EntityOptions) -> Result<EntityReport> {
        let share = options.min_completeness;
        if !(share > 0.0 && share <= 1.0) {
            return Err(Error::invalid_option(
                "min_completeness",
                "a number in (0, 1]",
            ));
        }
        let decided = self.decide_pairs(
            (None, self),
            WeightedOptions {
                min_probability: options.min_probability,
                limit: usize::MAX,
                max_entries: options.max_entries,
                every_lane: false,
            },
            options.exhaustive,
            (
                options.max_exhaustive_pairs,
                options.max_semantic_comparisons,
            ),
            Some(options.max_pairs),
        )?;
        let graph = Graph::new(&decided.pairs, self.store().records().len());
        let reading = Reading {
            index: self,
            graph: &graph,
            vetoes: self.schema().fields().iter().any(|field| {
                matches!(&field.kind, FieldKind::Exact(exact) if exact.conflict == Conflict::Reject)
            }),
            max_size: options.max_entity_size,
        };
        let (backed, alone): (Vec<_>, Vec<_>) = graph
            .links
            .iter()
            .partition(|&&link| graph.corroborated(link));
        let mut joining = Joining::new(reading);
        for share in [1.0, share] {
            joining.read(&backed, share)?;
            joining.read(&alone, share)?;
        }
        let group = Placing::new(reading, joining.groups(), share).place()?;

        // The links inside each group, named by a node, and the lightest.
        let mut inside = vec![0u32; graph.nodes()];
        let mut weakest = vec![f64::INFINITY; graph.nodes()];
        let mut split = Vec::new();
        let mut split_pairs = 0;
        for (pair, &(left, right)) in decided.pairs.iter().zip(&graph.links) {
            let held = group[left as usize] as usize;
            if held == group[right as usize] as usize {
                inside[held] += 1;
                // Links are read heaviest first: the last is the lightest.
                weakest[held] = pair.weight;
            } else {
                split_pairs += 1;
                if split.len() < options.limit {
                    split.push(*pair);
                }
            }
        }
        // Nodes are in slot order, and the sort keeps it inside a group.
        let mut nodes: Vec<u32> = (0..to_node(graph.nodes())).collect();
        nodes.sort_by_key(|&node| group[node as usize]);
        let mut entities: Vec<Entity> = nodes
            .chunk_by(|&a, &b| group[a as usize] == group[b as usize])
            .filter(|members| members.len() > 1)
            .map(|members| {
                let held = group[members[0] as usize] as usize;
                let size = f64::from(to_node(members.len()));
                Entity {
                    members: members
                        .iter()
                        .map(|&node| graph.slots[node as usize])
                        .collect(),
                    completeness: f64::from(inside[held]) / (size * (size - 1.0) / 2.0),
                    min_probability: decided.probability(weakest[held]),
                }
            })
            .collect();
        entities.sort_unstable_by_key(|entity| entity.members[0]);
        let split = decided.explain(self, &split)?;
        let (qualifying_pairs, candidates) = (decided.total, decided.candidates);
        let (candidate_truncated, approximate) = (decided.truncated, decided.approximate);
        let (weights, fit) = decided.learned();
        Ok(EntityReport {
            entities,
            split,
            qualifying_pairs,
            split_pairs,
            candidates,
            candidate_truncated,
            approximate,
            weights,
            fit,
        })
    }
}

/// A node or a count of nodes: they are numbered below the records of an
/// index, whose slots fit `u32`.
fn to_node(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// The links as a graph over the records that have one. Nodes are numbered
/// in slot order: the order of the nodes is the order of the records.
struct Graph {
    /// Slot of each node.
    slots: Vec<usize>,
    /// The two nodes of each link, lower first, in the order of the links.
    links: Vec<(u32, u32)>,
    /// Where the neighbours of each node start in `near`, then their end.
    starts: Vec<usize>,
    /// The neighbours of every node, each node's in increasing order.
    near: Vec<u32>,
}

impl Graph {
    /// The graph of `pairs` over an index of `records` slots.
    fn new(pairs: &[Ranked], records: usize) -> Self {
        const UNLINKED: u32 = u32::MAX;
        let mut node_of = vec![UNLINKED; records];
        for pair in pairs {
            node_of[pair.left] = 0;
            node_of[pair.right] = 0;
        }
        let mut slots = Vec::new();
        for (slot, node) in node_of.iter_mut().enumerate() {
            if *node != UNLINKED {
                *node = to_node(slots.len());
                slots.push(slot);
            }
        }
        let links: Vec<(u32, u32)> = pairs
            .iter()
            .map(|pair| (node_of[pair.left], node_of[pair.right]))
            .collect();
        let mut starts = vec![0usize; slots.len() + 1];
        for &(left, right) in &links {
            starts[left as usize + 1] += 1;
            starts[right as usize + 1] += 1;
        }
        for node in 0..slots.len() {
            starts[node + 1] += starts[node];
        }
        let mut near = vec![0u32; 2 * links.len()];
        let mut next = starts.clone();
        for &(left, right) in &links {
            for (from, to) in [(left, right), (right, left)] {
                near[next[from as usize]] = to;
                next[from as usize] += 1;
            }
        }
        for node in 0..slots.len() {
            near[starts[node]..starts[node + 1]].sort_unstable();
        }
        Self {
            slots,
            links,
            starts,
            near,
        }
    }

    fn nodes(&self) -> usize {
        self.slots.len()
    }

    fn near(&self, node: u32) -> &[u32] {
        &self.near[self.starts[node as usize]..self.starts[node as usize + 1]]
    }

    /// Whether something corroborates a link: its two nodes are both linked
    /// to a third, or one of them has no other link. A link between two
    /// nodes that each have other links, none in common, is not.
    fn corroborated(&self, (left, right): (u32, u32)) -> bool {
        let (mut few, mut many) = (self.near(left), self.near(right));
        if few.len() > many.len() {
            std::mem::swap(&mut few, &mut many);
        }
        few.len() == 1 || few.iter().any(|node| many.binary_search(node).is_ok())
    }
}

/// What building entities reads: the index, its links and the limits.
#[derive(Clone, Copy)]
struct Reading<'a> {
    index: &'a SearchIndex,
    graph: &'a Graph,
    /// Whether a field of the schema can veto a pair.
    vetoes: bool,
    /// Largest group, in nodes.
    max_size: usize,
}

impl Reading<'_> {
    /// Whether a discriminant field forbids the records of two nodes to be
    /// one entity.
    fn vetoed(&self, left: u32, right: u32) -> Result<bool> {
        let records = self.index.store().records();
        let record = |node: u32| &records[self.graph.slots[node as usize]];
        vetoed(self.index.schema(), record(left), record(right))
    }
}

/// The links across two groups.
#[derive(Clone, Copy)]
struct Across {
    links: u32,
    /// Two of their records have a veto: the groups never join.
    vetoed: bool,
}

/// The two names of a pair of groups, lower first.
fn across(first: u32, second: u32) -> (u32, u32) {
    (first.min(second), first.max(second))
}

/// Groups of nodes while they are joined. A group is named by one of its
/// nodes; which one does not change what is joined.
struct Joining<'a> {
    reading: Reading<'a>,
    /// The group a node was folded into: itself for the name of a group.
    into: Vec<u32>,
    /// Nodes of each group, at its name.
    size: Vec<u32>,
    /// The next node of the same group, in a ring.
    ring: Vec<u32>,
    /// The links across each two groups that have any.
    across: HashMap<(u32, u32), Across>,
}

impl<'a> Joining<'a> {
    /// Every node alone in its group.
    fn new(reading: Reading<'a>) -> Self {
        let graph = reading.graph;
        let alone = Across {
            links: 1,
            vetoed: false,
        };
        Self {
            reading,
            into: (0..to_node(graph.nodes())).collect(),
            size: vec![1; graph.nodes()],
            ring: (0..to_node(graph.nodes())).collect(),
            across: graph.links.iter().map(|&link| (link, alone)).collect(),
        }
    }

    /// The name of the group of `node`.
    fn group(&mut self, mut node: u32) -> u32 {
        while self.into[node as usize] != node {
            let above = self.into[self.into[node as usize] as usize];
            self.into[node as usize] = above;
            node = above;
        }
        node
    }

    /// Joins the groups of each link, in order, when at least `share` of
    /// the pairs across them are links, none of these pairs has a veto and
    /// the two together are within the size limit.
    fn read(&mut self, links: &[(u32, u32)], share: f64) -> Result<()> {
        for &(left, right) in links {
            let (first, second) = (self.group(left), self.group(right));
            if first == second {
                continue;
            }
            let sizes = (self.size[first as usize], self.size[second as usize]);
            if sizes.0 as usize + sizes.1 as usize > self.reading.max_size {
                continue;
            }
            let pair = across(first, second);
            let Some(&found) = self.across.get(&pair) else {
                continue;
            };
            let pairs = f64::from(sizes.0) * f64::from(sizes.1);
            if found.vetoed || f64::from(found.links) < share * pairs {
                continue;
            }
            if self.reading.vetoes && self.vetoed(first, second)? {
                // Groups only grow: the veto holds for what they become.
                if let Some(found) = self.across.get_mut(&pair) {
                    found.vetoed = true;
                }
                continue;
            }
            self.join(first, second);
        }
        Ok(())
    }

    /// Whether a pair across two groups has a veto.
    fn vetoed(&self, first: u32, second: u32) -> Result<bool> {
        let mut left = first;
        loop {
            let mut right = second;
            loop {
                if self.reading.vetoed(left, right)? {
                    return Ok(true);
                }
                right = self.ring[right as usize];
                if right == second {
                    break;
                }
            }
            left = self.ring[left as usize];
            if left == first {
                return Ok(false);
            }
        }
    }

    /// Makes one group of two. The smaller is folded into the larger: each
    /// of its links to a third group becomes a link of the larger one, so
    /// a node is read again only when its group at least doubles.
    fn join(&mut self, first: u32, second: u32) {
        let larger = (self.size[first as usize], second) >= (self.size[second as usize], first);
        let (kept, gone) = if larger {
            (first, second)
        } else {
            (second, first)
        };
        self.across.remove(&across(kept, gone));
        let graph = self.reading.graph;
        let mut member = gone;
        loop {
            for &other in graph.near(member) {
                let other = self.group(other);
                if other == kept || other == gone {
                    continue;
                }
                let from = across(gone, other);
                let Some(moved) = self.across.get_mut(&from) else {
                    continue;
                };
                moved.links -= 1;
                let vetoed = moved.vetoed;
                if moved.links == 0 {
                    self.across.remove(&from);
                }
                let to = self.across.entry(across(kept, other)).or_insert(Across {
                    links: 0,
                    vetoed: false,
                });
                to.links += 1;
                to.vetoed |= vetoed;
            }
            member = self.ring[member as usize];
            if member == gone {
                break;
            }
        }
        self.into[gone as usize] = kept;
        self.size[kept as usize] += self.size[gone as usize];
        // Two rings exchanging the node that follows one of each are one.
        self.ring.swap(kept as usize, gone as usize);
    }

    /// The group of each node, named by its first node.
    fn groups(mut self) -> Vec<u32> {
        let mut first = vec![u32::MAX; self.into.len()];
        (0..to_node(self.into.len()))
            .map(|node| {
                let group = self.group(node) as usize;
                if first[group] == u32::MAX {
                    first[group] = node;
                }
                first[group]
            })
            .collect()
    }
}

/// Groups of nodes while each node is placed where it has the most links.
/// A group keeps the name it starts with, whichever nodes it then holds.
struct Placing<'a> {
    reading: Reading<'a>,
    share: f64,
    /// The group of each node.
    group: Vec<u32>,
    /// Nodes of each group, at its name.
    size: Vec<u32>,
    /// Links inside each group, at its name.
    inside: Vec<u32>,
    /// The nodes [`Self::walk`] reached, and whether it reached each node.
    reached: Vec<u32>,
    seen: Vec<bool>,
}

impl<'a> Placing<'a> {
    /// Starts from groups in one piece, each named by one of its nodes.
    fn new(reading: Reading<'a>, group: Vec<u32>, share: f64) -> Self {
        let nodes = group.len();
        let mut size = vec![0u32; nodes];
        for &held in &group {
            size[held as usize] += 1;
        }
        let mut inside = vec![0u32; nodes];
        for &(left, right) in &reading.graph.links {
            if group[left as usize] == group[right as usize] {
                inside[group[left as usize] as usize] += 1;
            }
        }
        Self {
            reading,
            share,
            group,
            size,
            inside,
            reached: Vec::new(),
            seen: vec![false; nodes],
        }
    }

    /// The group of each node once no node moves, or after
    /// [`PLACING_PASSES`] passes.
    fn place(mut self) -> Result<Vec<u32>> {
        for _ in 0..PLACING_PASSES {
            if !self.pass()? {
                break;
            }
        }
        Ok(self.group)
    }

    /// Moves each node, in order, to the group it has the most links with:
    /// more than with its own, the first by name of equal ones, among the
    /// groups that can take it. Returns whether a node moved.
    fn pass(&mut self) -> Result<bool> {
        let graph = self.reading.graph;
        let mut moved = false;
        let mut beside: Vec<u32> = Vec::new();
        for node in 0..to_node(graph.nodes()) {
            let home = self.group[node as usize];
            beside.clear();
            beside.extend(
                graph
                    .near(node)
                    .iter()
                    .map(|&other| self.group[other as usize]),
            );
            beside.sort_unstable();
            let count = |links: &[u32]| to_node(links.len());
            let at_home = beside
                .chunk_by(|a, b| a == b)
                .find(|links| links[0] == home)
                .map_or(0, count);
            let mut best = None;
            let mut most = at_home;
            for links in beside.chunk_by(|a, b| a == b) {
                let (to, links) = (links[0], count(links));
                if to != home && links > most && self.takes(node, to, links)? {
                    best = Some(to);
                    most = links;
                }
            }
            let Some(best) = best else { continue };
            if !self.holds_without(node, home, at_home) {
                continue;
            }
            self.size[home as usize] -= 1;
            self.size[best as usize] += 1;
            self.inside[home as usize] -= at_home;
            self.inside[best as usize] += most;
            self.group[node as usize] = best;
            moved = true;
        }
        Ok(moved)
    }

    /// Whether `group` can take `node`, which has `links` links with it:
    /// that is enough of the group, the size limit holds, and the node has
    /// no veto with a node of the group.
    fn takes(&mut self, node: u32, group: u32, links: u32) -> Result<bool> {
        let size = self.size[group as usize];
        if f64::from(links) < self.share * f64::from(size) || size as usize >= self.reading.max_size
        {
            return Ok(false);
        }
        if !self.reading.vetoes {
            return Ok(true);
        }
        // The group is in one piece: a walk from a neighbour reaches it all.
        let graph = self.reading.graph;
        let inside = |other: &&u32| self.group[**other as usize] == group;
        let Some(&start) = graph.near(node).iter().find(inside) else {
            return Ok(false);
        };
        self.walk(start, group, node);
        for &other in &self.reached {
            if self.reading.vetoed(node, other)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether the group `home` of `node`, which has `lost` links with it,
    /// stays in one piece and as complete without the node.
    fn holds_without(&mut self, node: u32, home: u32, lost: u32) -> bool {
        let rest = self.size[home as usize] - 1;
        if rest < 2 {
            return true;
        }
        let pairs = f64::from(rest) * f64::from(rest - 1) / 2.0;
        if f64::from(self.inside[home as usize] - lost) < self.share * pairs {
            return false;
        }
        let graph = self.reading.graph;
        let inside = |other: &&u32| self.group[**other as usize] == home;
        let Some(&start) = graph.near(node).iter().find(inside) else {
            return false;
        };
        self.walk(start, home, node);
        self.reached.len() == rest as usize
    }

    /// Fills `reached` with the nodes of `group` that links join to `start`
    /// through nodes of the group other than `without`.
    fn walk(&mut self, start: u32, group: u32, without: u32) {
        let graph = self.reading.graph;
        self.reached.clear();
        self.reached.push(start);
        self.seen[start as usize] = true;
        let mut next = 0;
        while let Some(&node) = self.reached.get(next) {
            next += 1;
            for &other in graph.near(node) {
                if other != without
                    && self.group[other as usize] == group
                    && !self.seen[other as usize]
                {
                    self.seen[other as usize] = true;
                    self.reached.push(other);
                }
            }
        }
        for &node in &self.reached {
            self.seen[node as usize] = false;
        }
    }
}
