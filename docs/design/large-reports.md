# Reports larger than memory

Status: a plan, with the first two steps half done. Nothing here is an API yet. The goal is a complete report on 10 million records, then 100 million, on one machine with 16 GiB of memory, at most 9 GiB of it for Univo. The pairs, scores and probabilities stay those of the [exact search](search.md): an approximate mode would be a separate, explicit choice.

## Where memory goes today

Synthetic persons with six text fields, read from an Arrow table, `find(min_probability=0.99)`, Linux x86-64, 16 threads, median of three runs at 1,000,000, one run at 2,000,000. Bytes per record above the process that holds the table:

| Records | After `add` | Peak of the report |
| --- | --- | --- |
| 1,000,000 | 425 | 978 |
| 2,000,000 | 396 | 954 |

Extrapolated, not measured: about 9 GiB at 10 million records, above the table and before the matches. That does not fit yet.

One text field is far smaller, and 10 million names are [measured](../development/performance.md#ten-million-names): 58 s in lexical mode at a minimum of 0.8, 16 s in edit mode at 0.85, for a process of 4.2 GiB. Real place names, which match far more, take up to 7.9 GiB.

What was done so far, [measured](../development/performance.md#memory-of-large-reports) at each step:

- **What repeats is shared.** A city or a first name is prepared once for all its records, and so are the tables that the bounds of a search read. A temporary index keeps no table of IDs and no list for a record that equals no other ([exact index](exact-index.md)).
- **Trigrams take 4 bytes** in most texts instead of 8 ([lexical search](lexical-search.md)).
- **Short texts keep no trigrams.** Those of a text of at most 64 characters took more memory than the text. They are read from it when it is compared or filed. How common each value is takes 4 bytes per record, not a table by value.
- **Freed memory goes back to the system** between the steps of a report on 131,072 records or more. On Linux with glibc, it otherwise stays in the process, where Python cannot use it for the matches.
- **Records are kept in columns** in a temporary index: at the peak, [over a fifth less for persons, more than half less for names](../development/performance.md#records-in-columns).
- **Matches share their strings.**
- **Matches stay in Rust until they are read**, as Python objects or as an [Arrow stream](../reference/api.md#a-report-as-a-table) of batches of 65,536.

## Steps

Each step gives the same report as the one before, on the same data, and is measured at 1 million records before the next size.

1. **Records in columns.** *Half done.* A temporary index without a semantic field keeps, for each field, one number of 4 bytes per record, each value once (32 bytes and its text), and the trigrams of long texts only (`crates/univo-core/src/records.rs`). The same comparisons read a record kept this way or on its own. What is left at the peak is around them: the report [by value](search.md#pairs-by-value) numbers the values again, counts them by record, and keeps a summary of 64 bytes for each text, whose signature it also copies for its own bounds. *Target: at most 500 bytes per record at the peak, so that 10 million fit in 5 GiB.*
2. **Results as a stream.** *Half done.* An Arrow stream gives the matches in batches, to Polars, PyArrow, DuckDB or a Parquet writer, and [reading it](../development/performance.md#matches-read-as-a-table) takes no more memory for more matches. The report itself still holds every match in Rust, a few hundred bytes each: they must be written as they are found. *Target: memory that does not grow with the number of matches.*
3. **Input as a stream.** Batches of an Arrow stream are read once and released, which `add` already does. A reader of files must then be accepted without its table being in memory. *Target: the table is never held.*
4. **Work in shards.** *Begun for one text field:* the keys of the [join](lexical-search.md#all-pairs) are filed part by part in memory, never all at once. A pair is kept by the first field that proposes it, a rule that reads the two records only. The lists of one field, for a range of its values, are therefore a unit of work that needs nothing from the others and never repeats their pairs. The numbers of the records are written to files in a directory the caller chooses, sorted by the value of each field, and a shard reads its part. *Target: a peak that follows the memory budget the caller sets, not the number of records.*
5. **Resuming.** A shard writes its pairs to one file, renamed when it is complete. A manifest holds the fingerprints of the schema, of the input and of the learned weights, and the version of the format. A run with another fingerprint is refused, never mixed.

Steps 1 to 3 are meant for 10 million records, steps 4 and 5 for 100 million.

## What may fail

- **Time still grows faster than the records.** The pairs compared went from 0.59 to 1.7 billion from 1 to 2 million persons. Reading a list through a second field slows this growth and does not stop it. If 10 million records take more than an hour, lists need a third field, before any work on 100 million.
- **One text field has no second field.** By score on names alone, the lists of the [join](lexical-search.md#all-pairs) grow with the data. Keys of two parts, filed part by part, and bounds kept in the lists bring 10 million names within reach; the search is still more than linear, and 100 million would need keys of three parts, or another method.
- **Matches of common texts.** Among 9.2 million names of places, 19.9 million pairs reach 0.85 in edit mode, most of them two places of one name. A match kept in Rust takes several hundred bytes: they, not the search, set the peak. Step 2 is to come before larger sizes.
- **Distinct values also grow.** Emails are nearly as many as records. They must be sharded too, by the keys of the join, or step 4 does not hold its budget.
- **Meaning.** The semantic scan compares every pair of a partition. An exact bound on clusters is to be tried; it may not rule out enough.

## Acceptance

- The digest of the pairs and probabilities is equal to that of the report in memory, at 1 million records, for budgets that force one shard and many.
- The peak of the process, the size of the files and the time are reported at 1, 2 and 10 million records, on persons and on skewed values with very large lists.
- A run killed between two shards, then resumed, gives the same digest.
- Files are created only in the directory the caller chose, and removed at the end unless the caller keeps them.
