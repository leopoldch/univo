# Lexical candidates

`univo-engine` finds the records whose text is lexically similar to a query's, through an inverted index of character trigrams, without comparing every pair. One `LexicalIndex` covers one text field that is not semantic. [Search](search.md) combines it with the exact, semantic and value lanes.

## Contract

Records live in a `RecordStore`, bound to one schema, with unique typed IDs and an explicit record limit, both checked for a whole batch before any record is stored. The store is append-only: records are never reordered, replaced or removed, so an index built from it stays valid for the records it covers.
- **Building:** `LexicalIndex::new(&store, field)` indexes the records already stored.
- **Updating:** `index.update(&store)` indexes the records appended since the last update.
- **Store check:** `index.search(&store, query, threshold, max_entries)` checks, in constant time, that `store` is the store the index was built from and that no record was appended since the last update. Otherwise it returns `state.index_out_of_sync` and never reads mismatched records. The store has an identity and is deliberately not `Clone`, so two diverging copies cannot share it.

The search returns every record of the query's partition whose lexical similarity to the query is at least `threshold`, most similar first, then by slot.
- **Threshold:** it must satisfy `0 < threshold ≤ 1`; any other value, NaN included, is refused with `parameter.threshold` (`InvalidParameterError`, also a `ValueError`, in Python).
- **Similarity** is the scoring rule itself (`lexical_similarity`, see [scoring](../reference/scoring.md)): the larger of the edit similarity, for texts of at most 64 characters, and the trigram Jaccard index.
- **Trigrams** are kept with a prepared text only above 64 characters, where they alone decide. A shorter text is compared with those of the query put once in a small table (`ShortText`), without allocating, for ASCII texts; the others compute both sides. The result is the same number either way.
- **Edit mode:** the similarity is the edit similarity alone, for texts of any length ([scoring](../reference/scoring.md#edit-mode)).
- **Completeness:** without a work limit, the result is exactly what comparing the query with every record would give.
- **Work limit:** `max_entries` caps the index entries read. When it stops the search, `truncated` is set and matches may be missing; the matches returned are still correct.
- **Counters:** `entries_read` and `candidates_verified` report the work done. A candidate rejected by its summary counts as verified, as it was before summaries existed.
- **Missing text:** blank, missing and null texts are neither indexed nor matched, as in scoring.
- **Partitions:** postings are keyed by partition fingerprint, and the partition of every candidate is compared by value before it is scored, so a fingerprint collision cannot cross a partition. A candidate its summary rejects is not compared: a collision could only add it to `candidates_verified`.
- **Schema:** records prepared with another schema are refused by the store, and queries by the search, with `state.schema_mismatch`.

## How the search stays complete

Every candidate is verified with the scoring function, so the index only has to never miss one. With `A` the query's trigram set, padded with two spaces at each end:

- **Jaccard filter.** A Jaccard index of at least `t` implies at least `⌈t·|A|⌉` shared trigrams. A match therefore shares at least one of any `|A| − ⌈t·|A|⌉ + 1` trigrams of `A`; the search reads the rarest ones.
- **Edit filter.** An edit similarity of at least `t` bounds both the candidate's length (`t·m ≤ n ≤ m/t`) and the edit distance (`d ≤ (1−t)·max(m, n)`). The search cuts the padded query into `d + 1` disjoint segments of at least three characters. Each edit destroys at most one segment, so one segment survives intact in the match, with all its trigrams. Reading the rarest trigram of each segment is therefore enough.
- **Length scan.** When the query is too short for `d + 1` segments of three characters, the records of the lengths concerned are scanned instead.
- **Edit mode.** The Jaccard filter is not needed, and the edit filter has no limit of length. A text of more than 64 characters is cut once, for the largest distance its longest match may have: the segments of a smaller distance would find nothing more. In the filters below, only the bounds on edits apply, and the character counts, which stop at 255, exist for every text.
- **Size filter.** Before a candidate's text is read, its length and trigram count, stored per record, must allow at least one of the two similarities to reach `t`.
- **Summary filter.** Each record also stores a 48-byte summary: a 128-bit signature, the bit of each of its trigrams' hash, and for texts of at most 64 characters its character counts in 32 hashed buckets. The signature is stored with the two sizes, in 32 bytes that are read for every candidate and reject most of them; the character counts are stored apart, and the record itself is read last. Records of one batch that share a prepared text share its summary and sizes, found through 4 bytes per record, when that saves more than a quarter of them. These 32 bytes are fetched for 32 candidates at a time, ahead of the decisions: in an index larger than the cache, the fetches then wait for memory together. With `B` the candidate's set:
  - **Missing trigrams.** A bit of `A` absent from `B`'s signature stands for at least one trigram of `A` missing from `B`. Collisions can only hide missing trigrams, never invent them. The shared trigrams are therefore at most `min(|A| − m_A, |B| − m_B)`, with `m_A` and `m_B` the bits each side lacks, which bounds the Jaccard index from above.
  - **Edits.** One edit destroys at most three trigram positions, so `max(m_A, m_B)` missing trigrams need at least `⌈max(m_A, m_B) / 3⌉` edits (the q-gram bound, [Ukkonen, 1992](https://www.cs.helsinki.fi/u/ukkonen/TCS92.pdf)), and at least `|m − n|`.
  - **Characters.** One edit removes at most one character and adds at most one, so the edits are at least the larger of the characters each side has in excess (the bag distance). Counting by bucket can only merge differences, never create them. It is read only when the trigram bound has not already rejected the candidate. With the edits above, it bounds the edit similarity from above.
  - **Rejection.** A candidate is rejected only when both bounds are below `t`. They are computed with the comparator's own float arithmetic, so a score exactly at `t` passes. Otherwise the scoring function verifies the candidate, unchanged.
- **Records already read** are tracked in a bitmap over the index when the query's partition is a large share of it, in a hash set otherwise, so a search in a small partition does not allocate for the whole index.

## All pairs

`find` and `group` search every record. In a search, only the query's keys can be chosen; the postings then hold every record with one of the trigrams read, a constant share of the partition. In a report both sides of a pair are known, so each record is filed under the few keys a match must share with it, for the report's threshold (`crates/univo-engine/src/lexical/join.rs`):

- **Edit keys.** With `d` the largest edit distance that two lengths allow, a text is filed under its `d + 1` disjoint segments, each with its length, `d` and its rank. Some segment `i` is intact with exactly `i` edits before it and at most `d - i` after it, so it is in the other text shifted by at most `i` positions. The query looks up those few substrings (Pass-Join, Li et al., VLDB 2011).
- **Shortened texts.** Short texts with several edits have segments of one or two characters: a postcode of eight characters at 0.7 may have two edits, and its three segments are each in thousands of others. Let `n` be the length of the longer of two texts, and `m` that of the other. At a distance of at most `d`, the longer one without some `d` of its characters is the shorter one without some `d − (n − m)`: the edits remove no more, and removing characters in common makes up the rest. Each text is filed under all that such removals leave of it, 28 texts of six characters for two of eight, in place of its segments (the deletion neighborhoods of Bocek et al., 2007). They have many more keys, so a length takes them only when its segments have less than three characters, there are at most 128 ways to remove the characters, and a sample of 1,024 texts says that a search would read more than 32 times as many entries by the segments.
- **Jaccard keys.** Trigrams are ordered from the rarest, the same way for every record. Two sets of `a` and `b` trigrams whose Jaccard index reaches `t` share at least `s = ⌈t/(1+t)·(a+b)⌉` of them, hence one among the first `a − s + 1` of one and the first `b − s + 1` of the other (prefix filtering). Sets of at most 48 trigrams are filed with their size and the trigram's rank.
- **Two parts in one key.** One segment, or one trigram, is shared by a constant share of the records, so its list grows with them: a million synthetic names read 10,900 entries each at 0.8. Two at once are shared by far fewer. A length or a size takes such keys when a sample of 512 texts says that a search would be spared more than 8 entries for each key filed and looked up, 20 when [the list itself rejects them](#all-pairs), from a minimum of 0.69 and 65,536 records: below, even two parts are common, or lists are short. What such keys would still read is estimated from the same sample: in "invoice number 0012345 payment received", two segments of the sentence are in every text, as one is, and nothing is spared.
  - **Two segments.** The text is cut into `d + 2` segments. Take one away from the edits in each: the sums over the first segments end at −2 or less and go down by one at a time. Let `i` be the segment where they first reach −1, and `j` the one where they first reach −2. Neither has an edit, `i` edits are before `i`, `j − i − 1` between the two, and at most `d − j + 1` after `j`. The query looks up two of its substrings, each shifted by no more than that.
  - **Two trigrams.** Two sets that share at least `s ≥ 2` trigrams share two among the first `a − s + 2` of one and the first `b − s + 2` of the other: their two rarest in common, filed with both ranks.
  - **Part by part.** These keys are three times as many. All keys of a length and a distance, or of a size, are in one part; more than 3 entries for each record, from 2 million to 8 million in all, are filed one part after the other in the same table, and every record is searched for in each. Only the matches are kept from one part to the next.
  - **Reads that wait together.** The lists are far apart in memory, and one read waits about 100 ns. A search asks for all its lists before it reads the first (`read_ahead` in `crates/univo-simd`), a hint on x86-64 and nothing elsewhere.
- **One way.** From 65,536 records, a report that is not a link finds each pair from one of its texts, whichever comes first. By edits, the shorter text looks up the longer: a text is then filed for one distance, that of its own length. By Jaccard index, the larger set looks up the smaller, which is filed under its first `a − ⌈2t/(1+t)·a⌉ + 1` trigrams instead of `a − ⌈t·a⌉ + 1`: 3 instead of 5 for 22 trigrams at 0.8. Of two texts of one size, the first record looks up the second. Half of the lookups are left, and two fifths of the entries of two million names. The matches are then put back under the first record of each pair. Records left to the index, when long texts are not paired, find later ones only: such a report searches both ways.
- **Bounds in the lists.** Few of the entries read are matches, and reading the summary of each is a far read. The entries of a join filed by parts, or one way, hold 96 bits beside the slot (`Tags` in `join.rs`, `keep_near` in `crates/univo-simd`). In a list of trigrams, they are the signature folded once: a bit that one text has alone stands for a trigram it has alone, of which a match has at most `a − s`. In a list of segments, they tell for each of the 32 buckets of characters whether the text has one, two or three: the bits that one has alone are at most the characters it has in excess, and a match has at most `d` of them. 1.6% of the entries are left for 5 million names. They are counted four entries at a time with AVX2, one at a time elsewhere, with the same result.
- **One bound for each list.** A match by Jaccard index is in the lists of trigrams, and a match by edits in those of segments or shortened texts. A candidate is checked against the bound of its list only.
- **A few queries.** The values of a field that look for partly alike ones may be few among those filed, 34,000 of 795,000 postcodes in a million persons. Their keys are then marked first, in a table of two bits for each entry, and only the entries under a marked one are filed: 11 million instead of 31.
- **Long texts.** Two news articles share many trigrams, and even the rarest 40 of a text are each in hundreds of others. The pairs whose larger set has more than 48 trigrams are therefore found beforehand, by keys of several trigrams each (`crates/univo-engine/src/lexical/long.rs`). At most `d = a + b − 2s` trigrams are in one set only. Every trigram is dealt to one of `k` groups of five parts, with `k > d / 3`: one group holds at most two of those trigrams, so three of its five parts are the same on both sides, and the texts share the key of one of the ten choices of three parts (`PartEnum`, Arasu et al., VLDB 2006). `d` grows with the sizes, so texts are taken by classes of sizes, an eighth wide. Groups of six, eight or ten parts, half of which may differ, have more keys that fewer texts share: they pay for lower thresholds and more texts, and each class takes them when eight sampled keys say so. A part is kept as a 16-bit sum of hashes; comparing all the sums of two texts, of which at most `d` may differ, rejects nearly every pair that shares a key by chance. In a prototype on 100,000 news texts at 0.8, a text shared a key with about 25 others; its rare trigrams were found 17,000 times in others.
- **Long texts, edit mode.** The pairs whose longer text has more than 64 characters are found beforehand too (`crates/univo-engine/src/lexical/edits.rs`). With `d` the largest distance of a text of `n` characters, `d + 1` of its substrings of `q` characters are chosen, none overlapping another: one edit changes at most one, so the shorter text of a match holds one at least, shifted by few positions (the chunks of [Qin et al., SIGMOD 2011](https://doi.org/10.1145/1989323.1989431), cut there at multiples of `q`).
  - **Which ones.** Any choice is complete, so the one with the least total frequency is taken, found in a few passes over the text; the frequency of a substring is what the others read when they look it up.
  - **Two in common.** A text with room for `d + 2` is filed under as many, and shares two with each match. On 100,000 news texts at 0.85, this leaves 3.1 million pairs to verify instead of 33.
  - **Shifts.** A substring shifted by `s` positions has at least `|s|` edits before it, and as many after it as the ends then differ: their sum is at most the distance.
  - **Length `q`.** From 3 to 10 characters, as long as every text has room for `d + 1`: the one that costs a sample of 256 texts the least. At 0.75 only the shortest are left, which are in most texts; below about 0.7 none fits, and texts that long search the index.
  - **Verification.** The character counts, then the distance itself, which gives up on unrelated texts after about as many characters as the edits allowed.
  - **Very long texts.** An entry holds a position on 16 bits: a text of 32,768 characters or more is compared with every text long enough to match it, apart from the others. Beyond 65,536 such pairs, the index is searched instead.
  - **Cost.** Still quadratic, with a small factor: 32 million entries read for 100,000 news texts at 0.9, 227 million at 0.85, where the substrings are shorter and cover most of the text. Eight bytes per substring chosen, about 25 per news text at 0.9.
- **Too many long pairs.** When long texts share keys with more than all the records and 4,096 on average, or when more than 64 pairs per text, and four million in all, would be kept, they are filed under their rare trigrams with a class of sizes instead, and those of more than 160 trigrams search the index: thousands of copies of one article cost what they did.
- **Bounds as tables.** One threshold serves the whole report, so the bounds of the summary filter are inverted once: the most bits a signature may lack, by the length of the longer text, and the fewest trigrams two sets share, by the sum of their sizes. Most candidates are then rejected by comparing small integers, 32 at a time, without a division or an unpredictable branch. Only texts of more than 64 characters go through the bounds themselves.
- **Verification.** Keys are hashed into buckets, so a bucket can also hold unrelated records. The size and summary filters and the scoring function decide as in a search, and the partition is compared by value: the matches are the same.
- **A join of few records.** A join of the distinct values of a field, or of a sample of them, first lists the slots it files, when they are at most half of the records: no later step then asks every record.
- **When it applies.** From a minimum score of 0.6, at every number of records. Below it, the index is searched.
- **Lists of the index.** `find` and `group` work on an index of their own, which leaves its posting lists out until a query searches it (`SearchIndex::for_reports`): most reports never build them. Learning weights reads a few of them only: those of the trigrams and lengths of the 1,024 sampled records, cut after what one of their searches may read, with the full number of records of each so that the rarest are still chosen first. What is learned is the same. A text that many records share is read once for all of them, there and when the levels of the candidates are found: the summaries tell most texts that differ, with two bits for those that may be the acronym of another, and a text is compared in full only when its lexical similarity reaches the threshold. When a text is too long for a join, or when no join applies, they are built one field per thread. A stored index builds them as records are added, so that the first search is not slower than the next.
- **Work limit.** A query whose keys hold more than `max_entries` entries searches the index instead. The limit therefore truncates no query it did not truncate before, and fewer of them.
- **Memory.** About 16 entries of 4 bytes per name of 20 characters, and one 4-byte bucket for every one to two entries, for the duration of the report. Filed by parts, or one way: at most 3 entries of 16 bytes per record at once from 700,000 records, 2 million in all below and 8 million above, unless one length or size has more; and 4 bytes per record and 8 per pair found, until the searches end. A text shared by thousands of records, such as a city or "unknown", has as many matches as pairs of them: beyond 8 pairs per record, these searches are given up and each one is done when the report asks for it, with nothing kept. A length found by shortened texts has more: about 45 entries for a text of eight characters at 0.7, at most 128 for each longer length it can match. For long texts, two bytes per part of each text of the class of sizes at hand, about 170 for a text of 200 trigrams, and 8 bytes per text for each key being read by a thread.

`find` by probability joins the distinct values of each field rather than its records ([pairs by value](search.md#pairs-by-value)). When it cannot, it searches the index: the similarity it searches from differs from one record to the next.

## Cost

Synthetic company names of about 20 characters (two or three words of syllables and a number), 100,000 records in one partition, Apple M2, one thread:

| Threshold | Median | p95 | Records verified per query | Signatures only: median, p95 | No summary: median, p95 |
| --- | --- | --- | --- | --- | --- |
| 0.7 | 1.11 ms | 2.1 ms | 38,800 | 11.3–11.5 ms, 18.6 ms | 13.6–14.1 ms, 20.8 ms |
| 0.8 | 0.10 ms | 0.25 ms (budget 15 ms) | 8,000 | 0.23 ms, 0.75–0.77 ms | 2.9 ms, 6.3–6.5 ms |
| 0.9 | 15 µs | 33 µs | 620 | 18 µs, 37 µs | 0.23–0.27 ms, 0.58–0.66 ms |

- **Verified records.** They include those the summaries reject without scoring.
- **Without summaries.** The four columns on the right were measured before a record's sizes and signature shared 32 bytes, when the first two columns read 1.21 and 2.2–2.3 ms, 0.14 and 0.30 ms, and 18–21 and 38–45 µs.
- **Larger indexes.** A search reads the same share of the index at every size, and one entry read costs 8 ns up to 200,000 names, 9 ns at 400,000 and 12 ns at 800,000, where the entries no longer fit in the cache ([measurements](../development/performance.md#large-partitions)).
- **Thresholds.** At 0.7, an edit similarity allows many missing trigrams, so the trigram bounds alone reject little. The character counts reject most of what remains.

- **Build:** the index of 100,000 names builds in 35 ms, 27–30 ms without summaries (budget 75 ms), and takes about 20 MiB: 4 bytes per distinct trigram occurrence, one hash-map entry per distinct trigram and partition, and 64 bytes per record, 48 of them for the summary. Without summaries the index reported was 14.4 MiB instead of 20.4, with the vectors' spare capacity. The trigrams themselves stay with the prepared text: 4 bytes each when every character is below U+0400 (Latin and Greek scripts), 8 otherwise, in the same order.
- **Low thresholds are expensive by construction.** An edit similarity of 0.7 allows up to eight edits on 20 to 28 characters, so a complete search must examine a large part of the partition.
- **Small vocabularies cost more.** With names drawn from only twenty words, every trigram inside a word is frequent: 0.8 then takes 10 ms at p95.
- **Operating point:** U-010c chooses the threshold and the work limit by measuring the recall of duplicates against the exhaustive oracle.

## Validation

`crates/univo-engine/tests/lexical_search.rs`:
- **Oracle:**
  - every search equals a scan of every record for thresholds from 0.05 to 1;
  - lexical and hybrid fields, three partitions, typos, blank texts, Unicode, texts longer than 64 characters, and indexing in two batches.
- **Short strings:** `abc` and `xbz` share no trigram but reach an edit similarity of 1/3; they are found by the length scan.
- **Limits and schemas:**
  - truncation is reported, and its matches are a subset of the complete ones;
  - partitions, blank queries, foreign schemas and semantic fields are handled;
  - another store with the same records in another order, and a store with records appended since the last update, are refused; updating the index makes the new records searchable;
  - thresholds above 1, at or below 0, NaN and infinity are refused;
  - a small partition of a large index, searched through the hash set, still equals the scan.
- **Mutation checks:** reading one trigram instead of the rarest prefix, skipping the length scan, taking `d` segments instead of `d + 1`, and segments of two characters each make these tests fail.

Unit tests in `crates/univo-engine/src/lexical.rs` check the summary bounds against the scoring function:
- **Pairs.** Every pair of texts of up to four characters over `a`, `b`, a space and `é`, plus repetitions of 15 to 100 characters around the edit limit, and 160 names with typos, dropped and repeated words.
- **Thresholds.** 0.1, 0.5, 0.8, 0.9, 1, and each pair's score with the floats just above and below it.
- **Checks.** A rejected pair never reaches the threshold, and the bound rejects tens of thousands of pairs.
- **Mutation checks.** These tests fail when:
  - the edit bound uses `⌈m/2⌉` or `m_A + m_B`;
  - either comparison becomes strict;
  - one more trigram counts as missing;
  - the edit limit is applied at 64 characters instead of above it.
  - the bag distance adds the excess and missing characters instead of taking the larger, counts one more excess character per bucket, or counts characters twice;
  - the summary bound adds one edit to the bag distance.

  The oracle tests fail when a candidate is checked against another slot's summary.

Unit tests in `crates/univo-engine/src/lexical/join.rs` compare the join with scoring every pair:
- **Texts.** Families a few edits or a rotation apart, up to and beyond 64 characters, over two to six letters, in two partitions, and every text of up to four letters among two; thresholds from 0.6 to 1.
- **Threads.** The buckets are the same on one thread and on four.
- **Long texts.** Families of texts of 20 to 700 characters a few words apart, at the same thresholds, on one thread and on four, with some records left out, by the pairs found beforehand and by the keys that replace them.
- **Shortened texts.** Codes of 3 to 13 characters up to four edits apart, at the same thresholds, with the choice forced; and the hashes of a text shortened in every way.
- **Two parts in one key.** Texts with as many edits as allowed, often side by side, always hold two segments where they are looked for; joins forced to use such keys find what scoring every pair finds, in both modes.
- **Part by part, and a few queries.** Joins filed in parts find what the whole one does, on one source and on two, with removed records and with long texts paired or left to the index; a join for some queries serves them as one for all.
- **Bounds as tables.** They let through the same candidates as the bounds, on random sizes, counts and signatures, at ten thresholds and in both modes.
- **One way, bounds in the lists.** The joins filed in parts above are searched one way, but for the links and the long texts left to the index. The vector version of the bound keeps the same slots as the portable one and as counting bit by bit, on random lists (`crates/univo-simd/src/near.rs`).
- **Mutation checks.** For long texts, the tests fail with one group too few, a class of sizes that starts too high, a strict bound on the parts that differ, and a pair kept twice. The others fail when a shift, a prefix or a class of sizes is one short, when trigrams are not in order, when a candidate is kept twice, and when the last batch is dropped. For keys of two parts, they fail when a shift before, between or after the segments, a prefix or a rank is one short, when a list is checked against the other bound, when a part forgets the matches of the ones before, and when a text left to the index is not.

For the edit mode, the same file compares the join, the index and its bounds with the distance of every pair:
- **Texts.** Families of up to 90, then 300 characters over a few words, in two partitions, repetitions of up to 1,120 characters, at thresholds from 0.6 to 1; and pairs with as many edits as allowed, spread to leave one part of the text whole, replaced or removed.
- **Mutation checks.** The tests fail with one substring too few, substrings that overlap, two in common asked of every text, a strict bound on the shifts or on the characters, a text or a length skipped, counts kept from one text to the next, character counts that wrap, and segments for the smallest distance instead of the largest.

`crates/univo-engine/src/search/lanes.rs` compares whole reports, over two fields with removed records, with searches of the index one by one.

`crates/univo-engine/tests/lexical_search_budget.rs` enforces the build and search budgets in release builds.
