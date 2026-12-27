# Performance measurement

Speed is the main promise of Univo, so resource budgets are tested, not only documented.

## Budgets

[benchmarks/budgets.toml](../../benchmarks/budgets.toml) is the single source of enforced budgets. Changing a budget requires a measurement and the reason, in the same change.

Timed tests hold `univo_testkit::timing::exclusive()` while they measure, so the timed tests of one test binary never share the CPU. Without it, Cargo ran them in parallel, and preparing the standard workload measured 1,295 ns per record instead of 1,175 ns, up to 1,950 ns on a busy machine, against a 1,500 ns budget.

## Reference machine

| Item | Value |
| --- | --- |
| CPU | Apple M2 (4 performance + 4 efficiency cores) |
| Memory | 16 GiB |
| OS | macOS 27.0 |
| Toolchain | Rust 1.99.0, CPython 3.14.7 |
| Power | on mains, no other heavy workload |

Budgets are upper bounds on this machine with release builds.

## Shared CI runners

GitHub-hosted runners are noisy, and some are much slower than the reference machine. CI sets `UNIVO_PERF_SLACK` per platform, for the Rust and the installed-wheel tests alike, which multiplies **time** budgets only: 2.0 in general, 3.0 on Windows x86_64 runners, where preparing the standard workload took 343 ms against 150 ms budgeted, 3.0 for the Rust tests on macOS arm64 runners, where it took 304 and 350 ms (3 failures in 40 runs, against 129 ms on the reference machine), and 5.0 on macOS x86_64 runners, where it took up to 393 ms against 85 ms on the reference machine and `import univo` took 66 to 112 ms at p95 against a 20 ms budget. Their installed-wheel tests use 8.0, their Rust tests 5.0. Every Rust budget test records its measurement in the job summary of the CI run. Size and memory budgets are never relaxed. A failure on a shared runner is confirmed by repetition before it blocks a change; small regressions are detected on the reference machine, not in CI.

## Current measurements

| Measure | Result | Budget | Recorded |
| --- | --- | --- | --- |
| `import univo` p95, 50 fresh interpreters | 0.85 ms | 20 ms | 2026-10-07, U-005 |
| Compressed wheel, macOS arm64 | 0.154 MiB | 30 MiB then, 3 MiB since 2026-12-25 | 2026-10-07, U-005 |
| Wheel, Linux x86-64: compressed / installed | 2.582 / 6.084 MiB | 3 / 7 MiB, hard limits | 2026-12-27 |
| `prepare` on the standard workload, 100 000 records, single thread | 845 ns per record (85 ms) | 150 ms | 2026-10-07, U-006 |
| `normalize_text`, 140-byte French description | 150 ns | — | 2026-10-07, U-006 |
| `normalize_text`, ASCII name | 8.7 ns | — | 2026-10-07, U-006 |
| `prepare` on the standard workload, with trigrams for names | 1 100 ns per record (110 ms) | 150 ms | 2026-10-08, U-008 |
| `compare` of standard records of one partition, 1 000 000 pairs, single thread | 311 ns per pair (311 ms) | 550 ms | 2026-10-08, U-008 |
| `compare` of configurations with nested parameters, 1 000 000 pairs, single thread | 143 ns per pair (143 ms) | 250 ms | 2026-10-08, U-008 |

Rust performance budgets live in `crates/*/tests/perf_budget.rs`; they are ignored in debug builds and run by `cargo test --release`. Detailed numbers come from `cargo bench -p univo-core`.

## Dense incremental insertion (U-007 review)

Run `cargo test -p univo-engine --release --locked --test perf_budget -- --nocapture` to compare one batch with single-record batches at 10k, 20k and 40k. Every record has the same normalized text `same`, in one bucket, with either no ID or unique integer IDs inserted in decreasing order. No model, model footprint, network, cache or worker pool is involved. The benchmark times the full `add` path, including hashing, batch validation, allocations and posting insertion; raw-input preparation, index construction/destruction and verification searches are outside the timer. Each sample uses a fresh index. Results are medians of five after one warmup, with sample ranges printed and appended to CI job summaries.

Measured on 2026-10-07: Apple M2, 16 GiB, macOS 27.0.1, Rust 1.99.0, release, one thread. The previous implementation was measured with five samples and no separate warmup; its complete-bucket sort is the regression baseline, not a cross-machine comparison with the reviewer's Linux timings.

| Records | Previous single additions, no IDs | Current one batch, no IDs | Current single additions, no IDs | Current one batch, decreasing IDs | Current single additions, decreasing IDs |
| --- | --- | --- | --- | --- | --- |
| 10,000 | 46.0 ms | 0.350 ms | 0.520 ms | 1.381 ms | 1.591 ms |
| 20,000 | 182.4 ms | 0.521 ms | 0.851 ms | 2.662 ms | 3.055 ms |
| 40,000 | 718.0 ms | 1.146 ms | 1.739 ms | 5.406 ms | 6.199 ms |

At 40k, current single-addition samples ranged from 1.735 to 1.780 ms without IDs and 6.088 to 6.448 ms with decreasing IDs. The 25 ms insertion budget leaves room for allocator/runtime noise while rejecting the previous dense-bucket sorting cost, including the normal CI slack. It is not an end-to-end ingestion or search-latency target. Ordered ID postings add tree-node storage and another owned ID key; total RSS and byte budgeting remain separate work.


## Python Finder (U-011)

[Reproduction script](../../benchmarks/performance/python_finder.py), [raw measurements](../../benchmarks/performance/finder-macos-arm64.json). On 2026-10-11: Apple M2, 16 GiB RAM, macOS 27.0.1, CPython 3.14.7, Rust 1.99.0; portable CPU release wheel installed outside the repository. Fixed seed 11, 100,000 random 20-character ASCII names and integer IDs, one lexical field, one partition, one thread. Five repeats, 20 warmup queries then 1,000 newly converted queries per repeat (new IDs, one changed character); no model loaded, model footprint zero. Input generation, construction and index destruction are outside add/search timers. The full Python-to-Rust-to-Python path is timed. The final run starts after build/test processes finish; `pmset` reports AC power. Search uses `min_score=0.8`, output limit 10.

| Measurement | Result |
| --- | --- |
| Full `add` of 100,000 records | median 105.1 ms; range 99.6–114.5 ms |
| Full warm `search` p95 | median of five 0.406 ms; range 0.406–0.417 ms |
| Full warm `search` p99 | median of five 0.477 ms; range 0.458–0.489 ms |
| `import univo` p95 | 2.68 ms, 30 fresh interpreters |
| `Finder()` construction p95 | 0.017 ms, 30 fresh interpreters; facade import outside timer |
| Estimated index heap | 26.4 MiB, excluding prepared records and model |
| Process peak RSS | 177.3 MiB, including synthetic Python inputs and all repeat lifetimes |
| Compressed wheel | 1.664 MiB, macOS arm64 |
| Uncompressed wheel / native extension | 3.71 / 3.52 MiB |

All query assertions passed; candidate lanes were untruncated and returned the intended near-match. The random names make candidate retrieval selective: these numbers are a lexical integration benchmark, not the semantic standard workload, dense-match find or a quality estimate. The process RSS includes pre-generated data and the maximum across all repeats; it is not the isolated incremental engine RSS. Other platform wheel sizes and Finder performance have not been measured locally. The full release Rust suite passed before the exact fallback; final affected engine oracle/report tests also pass in release. The final installed wheel passes 1,050 Python/tool/corpus tests (three platform/conditional skips), outside the source tree with Rust absent from PATH. Native architecture checks pass separately.

## Python pair report review (#15)

[Reproduction script](../../benchmarks/performance/python_find_report.py), [raw comparison](../../benchmarks/performance/find-report-macos-arm64.json). On 2026-10-11, Apple M2 with 16 GiB RAM, macOS 27.0.1, CPython 3.14.7, Rust 1.99.0, portable CPU release wheels installed outside the repository. The baseline is commit `0e3d491`; the correction retains global output in a bounded heap and sorts once. Each of five repeats starts with a new temporary index: 10,000 records, first 150 identical names, then random 20-character ASCII names (seed 15), integer IDs, one lexical field, one partition, one thread, threshold 1, output limit 10,000. No model is loaded (zero model bytes). Input generation and Finder construction are outside timing; conversion, indexing, retrieval and report conversion are included. Build/test processes finished before measurement.

Median full `find` falls from 746.7 ms to 98.8 ms. Both versions count 11,175 pairs, retain 10,000 and report no candidate truncation. Process peak RSS (including Python inputs and repeat lifetimes) is 61.5 MiB before and 62.2 MiB after. This measures an early dense group followed by a sparse tail, not semantic scans, quality or a universal latency guarantee.

The corrected macOS arm64 wheel is 1.663 MiB compressed, with no dependency changes. It passes 1,065 Python/tool/corpus tests outside the source tree with Rust absent from PATH (three conditional skips). The Rust workspace suite and 16 affected engine report/oracle tests in release pass; clippy, mypy, formatting, generated error catalogue and documentation links pass. The semantic guard is also checked across multiple fields and partitions, at zero output and lexical lane limits, and with explicitly raised budgets.

## Semantic embedding reuse (U-013)

[Reproduction script](../../benchmarks/performance/python_embedding_cache.py), [raw measurements](../../benchmarks/performance/embedding-cache-macos-arm64.json). Apple M2 (8 cores), 16 GiB, macOS 27.0.1, CPython 3.14.7, Rust 1.99.0, portable CPU release macOS arm64 wheel installed outside the repository. The pinned default potion-base-8M model is local (29.49 MiB for the three required files), with files already in OS cache. One thread, five repeats per cache setting, fresh Finder per repeat, 1,000 synthetic English descriptions of about 30 words with integer IDs, 1,000 partitions (one target each). Input generation and construction are outside timing. Full add includes local model loading and conversion. Each repeat warms 20 queries, then times 1,000 complete search calls with reused selected text, new query IDs and changed unselected metadata, threshold 0.8, output limit 10.

Median of five search p95 values: 0.0721 ms with cache disabled, 0.0218 ms with the default 4 MiB cache. Median full add including local model load is 59.2 ms without cache and 59.9 ms with cache; this small difference is within measurement noise. The cache retains 1,000 entries in 1,475,218 accounted bytes, with 1,000 misses, 1,020 hits and zero evictions in the final repeat. All queries return the expected record without truncation.

This workload isolates semantic-text reuse rather than large-partition retrieval. It does not imply that cache hits accelerate every 100k search by the same ratio or improve quality. Process peak RSS across both settings/repeat lifetimes is recorded in the raw file; cache bytes are a conservative retained estimate, not an isolated RSS delta or peak bound. The measured compressed wheel is approximately 1.672 MiB; no dependency is added. The real-model U-012 threshold, held-out/group metrics, candidate/oracle results and critical regression measurements remain exactly equal. See the [cache contract](../design/embedding-cache.md).

## Explicit snapshots (U-014)

[Reproduction script](../../benchmarks/performance/python_snapshots.py),
[raw measurements](../../benchmarks/performance/snapshots-macos-arm64.json). On
2026-10-12: Apple M2, 16 GiB, macOS 27.0.1, CPython 3.14.7, Rust 1.99.0,
AC power, portable CPU release wheel installed outside the repository. Local
system temporary storage, OS-cache warm files, one thread, five fresh Finder
cycles per size in a fresh process. Synthetic seed 14: integer ID, 100 tenants,
random 20-character lexical name and 32-word semantic description. Default
potion-base-8M at pinned revision bf8b056651a2c21b8d2565580b8569da283cab23,
dimension 256, three model files totaling 29.49 MiB. Input generation is outside
timers. Add includes local model load/conversion/inference; save includes flush,
sync and verification; load includes local model verification/load, decoding,
validation and all secondary-index rebuilding. The original Finder is released
before load. Ten complete reports per cycle remain exactly equal after restore.
No network, cold-disk, power-interruption or universal latency claim.

| Records | Median full add | Median save | Median load | Generation size | Whole-process peak RSS, five cycles |
| --- | --- | --- | --- | --- | --- |
| 1,000 | 60.3 ms | 23.9 ms | 24.1 ms | 1.30 MiB | 110.4 MiB |
| 10,000 | 434.0 ms | 72.6 ms | 74.8 ms | 12.96 MiB | 203.9 MiB |
| 100,000 | 4,066.7 ms | 510.7 ms | 603.7 ms | 129.69 MiB | 960.8 MiB |

The spike first measured 1,087.0 MiB at 100k over five cycles. Bounding temporary
encoding/cache buffers to at most 1,024 texts and approximately 1 MiB of float
output reduces that peak by 126 MiB without changing vectors. The raw file keeps
both measurements. A separate single-cycle 100k process reaches 543.8 MiB after
add and 628.5 MiB after load (629.1 MiB by process end); these are cumulative
high-water marks, not isolated live allocations. Repeated in-process lifetimes
can increase high-water RSS even when the original Finder is released; freeing
objects does not promise that the allocator returns all pages to the OS.

These whole-process figures include Python-generated inputs, the model, records,
lanes, buffers and allocator effects. They do not validate the proposed 512 MiB
**incremental engine** memory target; no isolated RSS-delta gate is claimed and
that target remains unchanged/open. Large partitioned lexical indexes, exact
postings and allocation lifetimes still need profiling before a resource-budget
release claim. `index_bytes` is a retained estimate, not a peak RSS measurement.
The snapshot byte limit similarly does not enforce a process RAM cap.

The macOS arm64 compressed wheel is 1.742 MiB (112 linked packages, no new
transitive/native dependency). Installed-wheel tests pass 1,095 tests on each of
CPython 3.12 and 3.14 outside the source tree with Rust absent from PATH; one
conditional skip each. Rust codec/property tests and affected engine suites pass
in release, including abrupt process exits at twelve boundaries and a real-model
whole-batch versus chunked-row oracle. The [persistence contract](../design/snapshots.md)
documents Windows directory-sync and retained-generation limitations. Other
platform results await native CI; no release is published by U-014.

## U-015 mutations and compaction

[Reproduction script](../../benchmarks/performance/python_mutations.py) and
[raw samples](../../benchmarks/performance/mutations-macos-arm64.json). Release abi3 wheel,
Apple M2 / 16 GiB, macOS 27.0.1, CPython 3.14.7, Rust 1.99.0, one thread.
Five fresh processes per size, warm local potion-base-8M files at the U-014
pinned revision (29.49 MiB, dimension 256), cache disabled. Synthetic integer
IDs, 100 partitions, random 20-character lexical names and the U-014 semantic
description workload; generation is outside timers. The final repetitions ran
without concurrent builds/tests. These are workload measurements, not a
universal latency or quality guarantee.

After add, each process upserts one lexical-only batch, changes semantic text
in a separate batch, removes another batch, then performs 60 unchanged upserts.
The latter include periodic full lane/vector compaction without inference.
Ten updated-ID retrieval checks succeed per repetition. Mutation decisions are
also validated separately against a fresh exhaustive index, not inferred from
benchmark speed.

| Initial records | Batch size | Median full add, including model load | Median lexical-only upsert | Median semantic-changed upsert | Median remove | Median unchanged churn | Maximum churn call | Whole-process peak RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1,000 | 100 | 60.6 ms | 0.31 ms | 4.12 ms | 0.014 ms | 0.20 ms | 2.18 ms | 114.8 MiB |
| 10,000 | 1,000 | 425.4 ms | 2.98 ms | 41.41 ms | 0.101 ms | 2.23 ms | 25.19 ms | 312.4 MiB |
| 100,000 | 1,000 | 4,077.0 ms | 3.53 ms | 41.37 ms | 0.152 ms | 3.22 ms | 273.71 ms | 916.0 MiB |

Churn medians are the median of the five within-process medians; maxima and RSS
are the largest observations across repetitions. Each 100k process compacts
once during churn; smaller sizes compact twelve times. Retained slots stay
within twice the active capacity. The 100k result retains 99k active records
and includes the memory spike of rebuilding while the old index is still held.

The RSS figure includes Python inputs, the loaded model, all selected fields,
indexes, matrices and allocator high-water effects. It does **not** demonstrate
the 512 MiB incremental engine target. That budget remains unchanged and open;
compaction latency and peak memory need profiling before release. Removal only
masks data immediately; obsolete records/vectors are reclaimed on a later
mutation's compaction. See the [mutation contract](../design/mutations.md).

Validation: 208 Rust workspace tests pass (nine performance-budget tests ignored
in debug); seven mutation tests and engine snapshot units pass in release.
The four engine performance-budget suites pass in release, and 33 affected
cache/vector/oracle/corpus tests pass in release with the real pinned model.
Installed-wheel suites pass 1,108 tests plus one conditional skip on each of
CPython 3.12 and 3.14, outside the repository with Rust absent from PATH.
Ruff, mypy, fmt, clippy and documentation links pass. The final wheel is 1.762 MiB,
with the same 112 linked packages and no network crate; no dependencies or model
files were added. Cross-platform execution remains native CI's responsibility;
no release or merge is performed by this implementation.

## U-016 explicit HNSW

Protocol and vector recall,
[script](../../benchmarks/performance/python_ann.py) and
[raw samples](../../benchmarks/performance/ann-macos-arm64.json). Release abi3
wheel, Apple M2 / 16 GiB RAM, macOS 27.0.1, Python 3.14.7, Rust 1.99.0.
Pinned local potion-base-8M (29.49 MiB, dimension 256), no downloads,
embedding cache disabled. Synthetic ID/tenant/20-character name/32-word
description, fixed seed and threshold 0.9. Query changes one name character
and ID, keeps the semantic description. One warmup and 1,000 complete queries
per process, five fresh processes per configuration. Threads bound encoding;
ANN and scoring stay sequential. These measurements are workload-specific,
not a calibrated business profile or a universal retrieval guarantee.

Each table cell is the median across five processes; brackets give min–max
p95. p99 is published as the median of per-process p99 and is exploratory
with 1,000 samples. Timed add includes model loading and graph construction.
RSS is handled separately because snapshot reconstruction is optional.
Local test/build activity occurred during parts of graph construction;
the full release suite ran between processes with the benchmark paused.
No query benchmark ran concurrently with that release suite. The temporary-find
admission guard was tightened during this measurement campaign; it is not
used by the persistent add/search workload reported here.

| Records | Threads | Retrieval | Add median (ms) | Search p95 median [min–max] (ms) | Search p99 median (ms) |
| --- | --- | --- | --- | --- | --- |
| 1,000 | 1 | exact | 64.12 | 0.110 [0.107–0.114] | 0.128 |
| 1,000 | 1 | hnsw | 64.23 | 0.108 [0.103–0.110] | 0.125 |
| 1,000 | 4 | exact | 42.30 | 0.117 [0.116–0.118] | 0.131 |
| 1,000 | 4 | hnsw | 42.76 | 0.118 [0.117–0.120] | 0.131 |
| 10,000 | 1 | exact | 450.53 | 0.358 [0.356–0.362] | 0.394 |
| 10,000 | 1 | hnsw | 5,722.32 | 0.576 [0.544–0.710] | 0.789 |
| 10,000 | 4 | exact | 234.84 | 0.373 [0.361–0.377] | 0.432 |
| 10,000 | 4 | hnsw | 5,581.95 | 0.579 [0.555–0.627] | 0.790 |
| 100,000 | 1 | exact | 4,265.24 | 3.146 [3.100–3.573] | 3.594 |
| 100,000 | 1 | hnsw | 118,149.96 | 2.600 [2.410–3.112] | 3.112 |
| 100,000 | 4 | exact | 2,069.15 | 3.133 [3.078–3.140] | 3.582 |
| 100,000 | 4 | hnsw | 116,082.46 | 2.626 [2.516–2.781] | 3.128 |

At 1k no graph is allocated. At 10k the dense scan is faster; 10k is
only the small-partition safeguard, not a proven optimal crossover.
The dense default remains unchanged and `auto` is deferred.

The standard 100-tenant workload at 100k has only 1k records per partition,
so even an explicitly requested HNSW profile allocates no graph:

| Threads | Retrieval | Add median (ms) | Search p95 median [min–max] (ms) | Search p99 median (ms) |
| --- | --- | --- | --- | --- |
| 1 | exact | 4,405.58 | 0.275 [0.266–0.292] | 0.419 |
| 1 | hnsw | 4,416.03 | 0.282 [0.270–0.295] | 0.459 |
| 4 | exact | 2,185.62 | 0.285 [0.274–0.307] | 0.413 |
| 4 | hnsw | 2,186.30 | 0.285 [0.281–0.308] | 0.474 |

All 80,000 queries retain their known positive and return no other records
on this fixture; all 800 exhaustive audit queries agree. The lexical lane
can independently recover the positive, so this result does not prove
vector candidate recall or repair the failed U-012 quality gates.
Vector recall is separately measured on held-out ROR names: strict
recall@10 99.9951% at ef512, five processes with 2,048 queries each.
That background contains only 8,707 vectors: neither that test nor this
one-positive hybrid fixture proves 99% vector recall at 100k.

Whole-process maximum RSS at 100k, **one partition**, grouped by phase scope:

| Threads | Retrieval | Without snapshot (MiB, repetitions) | With snapshot/load (MiB, repetitions) |
| --- | --- | --- | --- |
| 1 | exact | — | 670.4, 5 |
| 1 | hnsw | 573.4, 3 | 887.5, 2 |
| 4 | exact | 412.1, 5 | — |
| 4 | hnsw | 576.3, 5 | — |

RSS includes Python inputs, selected records, model, vectors, lanes, graph
copies and allocator high-water effects. With load, both old and restored
Finder coexist. These scopes are not interchangeable; none is an isolated
incremental engine RSS gate. The 512 MiB target remains unchanged/open.
Graph retained-byte statistics are rough estimates, not a memory ceiling.

HNSW save/load were sampled 2 times at 100k, one thread: median save 539.22 ms, load including graph reconstruction 122.01 s. This is a phase-cost observation, not a five-repetition p95. Smaller snapshots falling below 10k restore the dense fallback; approximate retrieval can change without a generation change.

At 100k one-thread HNSW, 100 unchanged-vector upserts take median 0.680 ms and 100 removals 0.031 ms. Compaction still reconstructs the full graph and can be expensive; no mutation-latency guarantee follows.

Validation: 219 Rust tests in debug; the full release workspace passes
227 tests including all nine performance budgets and real-model tests.
After adding preliminary admission, all six ANN integration tests pass
in release. Installed-wheel suites pass 1,121 Python tests plus one
conditional skip on each of CPython 3.12/3.14, installed outside the source
tree with Rust absent from PATH. Clippy, fmt, Ruff, mypy, links and native
network audit pass. Local macOS arm64 wheel 1.789 MiB versus 1.762 MiB
U-015; 115 linked crate names versus 112. GitHub Actions jobs did not start
because account payments/spending limits block execution: no cross-platform
CI success is claimed. No model change, release or merge.

## Parallel all-pairs reports

[Script](../../benchmarks/comparison/scale.py), [raw results](../../benchmarks/performance/all-pairs-macos-arm64.jsonl), U-003 protocol: synthetic company names in one partition, one record in ten a near-duplicate with a typo, `min_score=0.8`, pairs turned into removals by SemHash's rule inside the timed section. Apple M2 (4 performance and 4 efficiency cores), 16 GiB, macOS 27.0.1, CPython 3.14.7, Rust 1.99.0, release build, potion-base-8M at `bf8b0566` in OS cache, one run per line, one process at a time. Wall time includes model loading; CPU time covers deduplication on every thread.

| Records | Configuration | Before (U-003) | 1 thread | 8 threads | CPU, 8 threads | Peak RSS, 8 threads |
| --- | --- | --- | --- | --- | --- | --- |
| 10,000 | lexical | 2.3 s | 1.1 s | **0.23 s** | 1.5 s | 43 MiB |
| 10,000 | semantic, exact | 2.6 s | 1.4 s | **0.36 s** | 2.1 s | 132 MiB |
| 10,000 | semantic, HNSW | 6.4 s | | 4.2 s | 8.4 s | 149 MiB |
| 30,000 | lexical | 18.8 s | 9.7 s | **1.9 s** | 12.7 s | 76 MiB |
| 30,000 | semantic, exact | 23.0 s | 11.7 s | **4.1 s** | 27.7 s | 179 MiB |
| 30,000 | semantic, HNSW | 39.7 s | | 20.4 s | 58.7 s | 231 MiB |
| 100,000 | lexical | 281 s | 124 s | **24.4 s** | 174 s | 182 MiB |
| 100,000 | semantic, exact | 251 s | 126 s | **66.5 s** | 485 s | 314 MiB |
| 100,000 | semantic, HNSW | 220 s | | 113 s | 343 s | 518 MiB |

Every configuration removes the same records as before. For reference, SemHash 0.5.0 takes 1.0 s, 2.5 s and 14 s on the same data with every core ([U-003](../benchmarks.md)).

- **Half the comparisons.** An all-pairs query now scans only the records after it, in the lexical verification and the dense semantic scan: one thread is about twice as fast.
- **Threads.** Lexical reports scale to 5.1× on 8 threads at 100,000 records. Dense semantic reports stop at 1.9× there: each query streams every later vector from memory, up to 100 MB at 100,000 records, so memory bandwidth, not arithmetic, bounds them from about 4 threads. The blocked scan below measures this cause in isolation and compares blocks of queries with each vector read.
- **HNSW** stays slower than the exhaustive scan up to 30,000 records; its graph is still built on one thread.
- **Small calls.** With `threads=1`, a lexical index creates no pool: `find` of 20 records takes 483 µs against 510 µs before, and `group` 83 µs against 85 µs (median of five runs of 2,000 calls). With `threads=4`, creating the index's pool adds about 25 µs to `find` and 50 µs to `group`.

## Blocked dense all-pairs

**Cause, in isolation.** [`dense_bandwidth`](../../crates/univo-engine/examples/dense_bandwidth.rs) times the scoring cosine of 256-dimensional vectors, query by query or in blocks of 64 queries sharing each row read, with the vectors in cache (1 MB) or in memory (100 MB, a 100,000-record partition). [Raw output](../../benchmarks/performance/dense-bandwidth-macos-arm64.csv); best of three, Apple M2 on battery at full charge, low-power mode off.

| Vectors | Mode | 1 thread | 4 threads | 8 threads | Read on 8 threads |
| --- | --- | --- | --- | --- | --- |
| 1 MB | query by query | 19.2 ns/dot | 5.7 ns | 4.1 ns | 253 GB/s (cache) |
| 100 MB | query by query | 20.5 ns | 8.3 ns | 10.1 ns | 102 GB/s |
| 1 MB | blocks of 64 | 10.9 ns | 3.3 ns | 2.4 ns | 6.6 GB/s |
| 100 MB | blocks of 64 | 11.3 ns | 3.3 ns | 2.6 ns | 6.1 GB/s |

Query by query, the in-memory scan stops near the M2's nominal 100 GB/s from 4 threads, and 8 threads are slower than 4; in cache the same work scales to 4.7×. In blocks, cache and memory give the same times: the scan no longer depends on memory bandwidth.

**End to end.** U-003 workload (synthetic names, one partition, `min_score=0.8`, [script](../../benchmarks/comparison/scale.py)), model load included, same conditions; [raw results](../../benchmarks/performance/blocked-dense-macos-arm64.jsonl).

| Records | Before, 1 thread | Blocked, 1 thread | Before, 8 threads | Blocked, 8 threads | CPU, 8 threads | Peak RSS, 8 threads | SemHash 0.5.0 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 10,000 | 1.4 s | 0.76 s | 0.36 s | **0.23 s** | 1.2 s | 131 MiB | 1.0 s |
| 30,000 | 11.7 s | 5.4 s | 4.1 s | **1.43 s** | 9.2 s | 179 MiB | 2.5 s |
| 100,000 | 126 s | 57 s | 66.5 s | **13.7 s** | 100 s | 347 MiB | 14.0 s, 643 MiB |

Every run removes the same records as before. Univo's search is exact; SemHash's index is approximate.

**Memory of similar data.** Blocks hold at most 2^20 candidates and split when they would hold more. 100,000 records with identical vectors, `groups(max_pairs=1)` on 8 threads, peak RSS above the index: 1,385 MiB with 16 semantic fields before the bound, 129 MiB with it; 153 MiB and 62 MiB with one field.

The all-pairs harness [`all_pairs`](../../crates/univo-engine/examples/all_pairs.rs) gives 11.2 ns per pair on one thread at 20,000 records, against 26.5 ns for the same kernel left to the compiler's vectorizer.

## Multilingual default model

The default model now has 128 dimensions instead of 256. Model-level budgets, release build, same reference machine:

| Measure | potion-base-8M | New default |
| --- | --- | --- |
| Load, verify and encode one text, median of 5 | 18 ms | 60 to 95 ms |
| 20,000 descriptions, 1 thread / 8 threads | 0.95 s / — | 0.82 s / 0.27 s |
| Exhaustive top-10 over 100,000 vectors, one thread | 2.5 ms | 1.2 ms |
| Search p95 at 100,000 records, one partition / ten / a group of 10,000 | 10.0 / 2.3 / 8.5 ms | 8.5 / 1.65 / 6.6 ms |
| Indexes for that workload | 156 MiB | 92 MiB |

Loading is slower because the tokenizer and the vocabulary are larger (105,879 tokens); it happens once per Finder, at the first semantic use.

**End to end.** Same U-003 workload as above, every core, model load included. Both tools use the new default model. Release wheel installed outside the tree, SemHash 0.5.0, on battery at 96%, low-power mode off; [raw results](../../benchmarks/performance/default-model-macos-arm64.jsonl).

| Records | Univo, potion-base-8M | Univo, new default | CPU | Peak RSS | SemHash, new default |
| --- | --- | --- | --- | --- | --- |
| 10,000 | 0.23 s | **0.23 s** | 0.7 s | 154 MiB | 1.24 s, 157 MiB |
| 30,000 | 1.43 s | **1.02 s** | 5.0 s | 184 MiB | 2.21 s, 226 MiB |
| 100,000 | 13.7 s | **8.17 s** | 50.9 s | 301 MiB | 8.72 s, 491 MiB |

Deduplication CPU time halves with the dimension. Univo's search stays exact and SemHash's approximate. Their thresholds differ, so the removal counts differ (9,688 and 4,120 at 100,000 records): this compares cost, not quality.

## Acronym evidence

Release builds, same reference machine, median of five runs, alternating `main` and the change three times.

| Measure | `main` | With acronym evidence |
| --- | --- | --- |
| Prepare 100,000 standard records | 1,140 ns per record | 1,290 ns per record |
| Compare one million standard record pairs | 327 ns per pair | 333 ns per pair |
| Compare one million configuration pairs | 157 ns per pair | 158 ns per pair |
| Lexical all-pairs at 100,000 records, every core | 26.4 s | 26.1 s |
| Semantic all-pairs at 100,000 records, every core | 8.17 s | 8.15 s |

- **What the cost buys.** The acronym and initials of each text are hashed once, at preparation, so that a comparison usually costs a few integer comparisons.
- **Preparation.** A first version that built them as strings doubled preparation (2,500 ns per record) and added 36 ns per compared pair.
- **The end-to-end runs.** They ran on battery and removed the same records. Their synthetic names contain no acronyms, so the acronym lane stays empty.

## Performance audit fixes

Apple M2, release wheels outside the source tree, `main` and the change alternated. Measured on battery from 35% down to 16%, low-power mode off.
- **Same results.** Five `find` and `group` configurations (lexical and semantic, minimum scores 0.6 to 0.9) return identical pairs, scores to the bit, explanations and groups. Snapshots are byte for byte identical.

| Measure | `main` | Change |
| --- | --- | --- |
| Semantic all-pairs, 100,000 names, every core | 7.45–7.76 s, 52–55 s CPU, 301 MiB | **4.75–4.84 s**, 32–33 s CPU, 270 MiB |
| Lexical all-pairs, 100,000 names, every core | 24.9–25.0 s, 182 MiB | 24.4 s, **159 MiB** |
| Add 100,000 records with IDs: peak RSS | 157.5 MiB | **135.0 MiB** |
| Save a 100,000-record semantic snapshot | 0.28–0.38 s | **0.20 s** |
| Load it | 0.29 s, 460 MiB | **0.23 s**, 403 MiB |
| 2,000 HNSW searches over 30,000 records | 1.20 s | 1.10 s |
| Search p95, group of 10,000 identical records | 6.45 ms | 6.22 ms |
| `find`, `group` and search at 30,000 records | — | within noise (±3%) |

With the same model, SemHash 0.5.0 takes 8.72 s on the 100,000-name semantic run ([multilingual default](#multilingual-default-model)).

- **Blocked dense scan.** For each group of eight queries and each row, the products of the first half of the dimensions come first. The rest is bounded by the product of the norms of the remaining dimensions (Cauchy–Schwarz), plus a rounding margin of `4·n·ε`.
  - **Skip.** When no query of the group can reach the lane threshold, the row is skipped.
  - **Otherwise.** The products continue from the same partial sums, so similarities are bit for bit those of the full kernel, and the dense lane keeps returning what the oracle returns.
- **Scoring without explanations.** Candidates are scored without building per-field explanations and with one vector buffer per query.
  - **Search** explains only the `limit` matches it keeps.
  - **`find`** feeds each worker's bounded heap directly and explains the kept pairs once the report is complete.
  - **`group`** explains none.
- **Exact buckets.** A bucket holding one ID stores it inline; a tree is built for the second, instead of one tree per distinct record.
- **Snapshots.** Records and vectors are written and read a few bytes at a time; they are now hashed and written in 64 KiB chunks. The digest and the format are unchanged.
- **HNSW.** The search explores `max(k, ef_search)` nodes and returns the first `k`. Every request up to `ef_search` is a prefix of one traversal, which is now done once instead of once per doubling of `k`.
- **Lexical all-pairs.** Posting lists hold slots in increasing order. The entries below the query's slot are skipped by binary search, yet still counted against `max_entries`, so truncation is unchanged.
- **Exhaustive all-pairs.** Each query streams the later slots of its partition directly, instead of copying the whole partition: `O(n²)` slot copies fewer over a report. Candidate counts are unchanged, since earlier slots were excluded anyway.
- **Dense lane of one search.** Slots are appended to the candidate list without the sort of `within`, as the list is sorted once anyway. The public `within` still sorts.
- **No prefix.** Below 16 dimensions, the kernel computes the products directly, with no bound and no norm.

Same machine, the change as first published against the change with the review fixes, alternated three times. It ran partly on battery and the reference itself varied from 5.1 to 8.9 s on one case, so only paired runs compare.

| Measure | Before review fixes | After |
| --- | --- | --- |
| Semantic all-pairs, 100,000 names | 5.06, 8.89, 8.03 s | 6.82, 8.24, 7.50 s |
| Semantic groups, 100,000 names | 6.92, 7.97, 7.47 s | 7.10, 7.93, 7.48 s |
| Exhaustive lexical all-pairs, 10,000 names | 5.87, 3.08, 3.04 s | 4.04, 2.95, 2.95 s |
| Exhaustive semantic all-pairs, 10,000 names | 0.86, 0.69, 0.67 s | 0.73, 0.58, 0.68 s |
| 2,000 dense searches over 100,000 names | 4.05, 3.18, 3.14 s | 3.60, 3.33, 3.30 s |

- **Within noise.** None of these changes is measurable here: the copies and the sort were small next to the scoring they precede. They remove work that grows with the partition.
- **Run order.** Alternating each pair in the same order favoured the first run by about 3% as the machine heated. In ABBA order, the semantic all-pairs run takes 8.77 s after the review fixes and 8.91 s before (means of four, with thermal throttling on both sides).
- **Kernel call.** A first version called `dots` for fields without a prefix next to `dots_reaching` in the scan loop. Two inlined kernels in that loop slowed the 100,000-name run from 5.0 to 8.3 s; the case now lives in `dots_reaching`.
- **Not kept.** Norms precomputed once per report, instead of once per block of 64 queries, were measured neutral (5.0–5.4 s on both sides): a row's norm costs a 64th of the products of a block. Same identical outputs as above.

## Lexical signatures

Each record of a lexical field keeps a 128-bit signature of its trigrams. Before the scoring function verifies a candidate, upper bounds of its Jaccard index and edit similarity, derived from the signatures, must allow the threshold ([lexical candidates](../design/lexical-search.md#how-the-search-stays-complete)). The search stays exact.

Apple M2 on battery, release wheels outside the source tree, one partition, minimum score 0.8, every core. The change before and after alternated in ABBA order:

| 100,000 names | Before | After | Speed-up |
| --- | --- | --- | --- |
| `find`, synthetic names | 30.8 s, 176–184 s CPU | **4.0–4.4 s**, 24–25 s CPU | ×7.3 |
| `group`, synthetic names | 33.8–33.9 s | **5.0–5.2 s** | ×6.6 |
| `find`, ROR names | 24.7–28.5 s, 152–158 s CPU | **12.1–13.0 s**, 73–78 s CPU | ×2.1 |
| `group`, ROR names | 26.6–28.4 s | **12.3–12.9 s** | ×2.2 |

- **Same results.** Six `find` and `group` configurations return identical pairs, scores to the bit, explanations, candidate counts and groups: synthetic and ROR names, minimum scores 0.8 over 100,000 records, 0.6 over 30,000 and 0.5 exhaustively over 5,000. Peak memory stays within 4 MiB.
- **ROR names.** These are 100,000 distinct names, labels, aliases and acronyms drawn from the ROR v2.14 dump (seed 0). They gain less than the synthetic names: there are 85,063 real matches to verify, and many short acronyms, whose candidates come from length buckets.
- **Cost.** The signatures take 16 bytes per record and lexical field. They add no dependency and change neither the scores, nor the snapshot format, nor the comparator, which still verifies every candidate the bounds admit.
- **Origin.** The approach comes from an external prototype: 3.50–3.78 s for the native engine on synthetic names, against 29.1–32.6 s.

## Lexical character counts

The summary of each short text adds its character counts in 32 hashed buckets to its trigram signature. The bag distance of two texts, the larger of the characters each has in excess, bounds their edit distance from below. It completes the q-gram bound, which edit distances let through on names that share words ([lexical candidates](../design/lexical-search.md#how-the-search-stays-complete)).

**Profile on ROR names.** 100,000 ROR names, minimum score 0.8, on `main`.
- **Where the time went.** About 70% of the busy time was scoring candidates and 20% reading postings; the signature check took 2%.
- **Candidates.** The signatures rejected 109 million candidates. 67 million more were scored for 84,000 matches.
- **What a stronger bound would remove.** Of the scored pairs that did not match:
  - a 256-bit signature would have rejected 78%;
  - the exact trigram counts, 94%;
  - the 128-bit signature with character counts in 16 buckets, 91%;
  - with 32 buckets, 97.8%;
  - with exact character counts, 99.2%.
- **Choice.** 32 buckets with the existing signature: 48 bytes per record, and no second pass over the trigrams.

Apple M2 on battery, release builds, one partition, minimum score 0.8, every core, `main` and the change alternated in ABBA order:

| 100,000 names | `main` | Change | Speed-up |
| --- | --- | --- | --- |
| `find`, ROR names, wheel | 8.9–9.2 s, 63 s CPU | **2.2–2.3 s**, 15 s CPU | ×4.0 |
| `group`, ROR names, wheel | 8.9–9.0 s | **2.4 s** | ×3.7 |
| `find`, synthetic names, wheel | 3.22 s, 23 s CPU | **1.86–1.89 s**, 13 s CPU | ×1.7 |
| `group`, synthetic names, wheel | 3.34–3.39 s | **2.08–2.09 s** | ×1.6 |
| `find`, ROR names, native engine | 9.6–10.7 s | **2.26–2.31 s** | ×4.4 |

- **Same results.** Six `find` and `group` configurations return identical pairs, scores to the bit, explanations, candidate counts and groups: synthetic and ROR names, at 0.8 over 100,000 records, 0.6 over 30,000 and 0.5 exhaustively over 5,000. The native engine's whole report hashes the same.
- **Memory.** Peak memory grows by 1 to 3 MiB at 100,000 names.
- **One search.** One thread, at 0.7, takes 1.21 ms instead of 11.3 ms at the median.
- **Index build.** It takes 35 ms instead of 29 ms.
- **Reproduce.** `cargo run --release -p univo-engine --example lexical_all_pairs -- names.txt 100000 8` prints the time and a hash of the report. The ROR sample is 100,000 distinct names from the ROR v2.14 dump, shuffled with seed 0.

## Distinct words

Release builds, Apple M2, `main` and the change alternated.

| Measure | `main` | Distinct words |
| --- | --- | --- |
| Compare 1,000,000 standard record pairs, alone | 325 ns per pair | 371 ns per pair |
| Prepare 100,000 standard records, alone | 1,175 ns per record | 1,255 ns per record |
| Lexical all-pairs, 100,000 ROR names, wheel | 2.06–2.09 s | 2.15–2.17 s |
| Semantic all-pairs, 100,000 synthetic names, wheel | 4.49–4.56 s | 4.46–4.52 s |
| Lexical all-pairs, 100,000 synthetic names, wheel | 1.91–1.97 s | 1.91–1.93 s |

- **Where it costs.** A 64-bit summary of content words, kept per text, settles most pairs without reading words. The standard comparison workload draws names from 23 words, so 14% of its pairs share one and take the word path.
- **Dead ends.** Splitting words on each comparison, word arrays on the stack and lazy article lookups each left the comparison at 460–490 ns.
- **Edit distance.** Variants are checked by a bounded edit distance instead of `edit_similarity`, whose ASCII path clears a 1 KiB table per call; a test checks that both agree.

## Single-record semantic search (#55)

`search` and `check_or_add` scan every vector of the partition. They now rule rows out from int8 codes first ([pruning](../design/vector-search.md#pruning)).

**Spike.** One query against 100,000 synthetic names embedded with the default model, threshold 0.8, one thread, median of 500 queries; every variant returned the same matches.

| Scan | 10,000 rows | 100,000 rows |
| --- | --- | --- |
| Full `f32` cosine (`main`) | 0.094 ms | 0.99 ms |
| Early exit after half the dimensions, as the issue proposed | 0.050 ms | 0.95 ms |
| Four rows at once, early exit | 0.042 ms | 1.05 ms |
| Int8 codes, then `f32` for the rows that can reach the threshold | 0.028 ms | 0.29 ms |

- **Bandwidth bound.** At 100,000 rows the scan reads 51 MB, more than the caches hold. Reading half of each row saves almost nothing, because the prefetcher streams whole rows. The int8 codes are a quarter of the bytes.
- **Code generation.** Inlined into the search's candidate function, the loop spilled registers and took 1.1 ms in the wheel against 0.61 ms in a Rust example. `extend_within` is kept out of line, and the per-row check inlined into it.

**Results.** Apple M2 on battery, release builds, `main` and the change alternated in ABBA order.

| Measure | `main` | Change |
| --- | --- | --- |
| `check_or_add`, semantic, 100,000 records, wheel, median | 1.32–1.34 ms | **0.52 ms** |
| `check_or_add`, semantic, 100,000 records, wheel, p95 | 1.44–1.46 ms | **0.56–0.57 ms** |
| Exhaustive top-10, 100,000 vectors of 128 dimensions | 1.23 ms | **0.51 ms** |
| Search budget, 10 partitions, median | 0.76–0.77 ms | **0.23 ms** |
| Search budget, 1 partition, median (lexical lane included) | 1.86–1.87 ms | 1.62 ms |
| Semantic all-pairs, 100,000 synthetic names, wheel | 4.57–4.70 s | 4.60–4.63 s |
| Load a snapshot of 100,000 semantic records, median of 7 | 256–261 ms | 275–292 ms |
| Peak memory, `check_or_add.py` | 281–285 MiB | 289 MiB |

- **Same results.** The 500 decisions of `check_or_add.py` and 101 searches at 0.5 hash the same, with scores, field scores and candidate counts to the bit.
- **Memory.** 140 bytes per distinct text at 128 dimensions: about 13 MiB for 100,000 distinct texts. The engine search budget reports its indexes at 113 MiB instead of 96 MiB.
- **Not affected.** All-pairs reports use the blocked scan, which does not read the codes.
- **Reproduce.** `python -I benchmarks/comparison/check_or_add.py --model-path $MODEL`, and `cargo test --release -p univo-engine --test vector_search_budget --test search_budget -- --nocapture`.

## Compiler of the published wheels

The 1.0.0 wheels were built with the Rust preinstalled on each runner. On macOS arm64 that was Rust 1.98.0, which compiles the blocked dense scan 1.65 times slower than Rust 1.99. The results are the same.

| 100,000 synthetic names, semantic all-pairs, every core | Dedupe time |
| --- | --- |
| PyPI wheel 1.0.0 | 7.5–7.8 s |
| Same code, built locally with Rust 1.98.0 | 7.6–7.9 s |
| Same code, built locally with Rust 1.99.0 or 1.99.1 | 4.5–4.8 s |

Apple M2 on mains power, CPython 3.14, the U-003 script with `--retrieval exact`, runs alternated. The wheel build now pins Rust 1.99.1; a new version is adopted with this measurement. The 1.0.1 wheel from PyPI, built that way, takes 4.41–4.43 s.

## Native encoder

The default model's BERT `WordPiece` tokenizer and mean pooling now run in Univo ([inference](../design/models.md#inference)), on the int8 table as stored. `model2vec-rs` expanded the table to `f32` and built the `tokenizers` structures; it still runs other tokenizers.

**Model.** [python_model.py](../../benchmarks/performance/python_model.py), the `_univo` model directly, one fresh process per measurement, files in the OS cache. Wheels of `main` and of the change built the same way, installed outside the source tree; three rounds in A B B A order; Apple M2 on battery, CPython 3.14.7. Ranges over the rounds; [raw results](../../benchmarks/performance/native-embedder-macos-arm64.jsonl).

| Measure | `main` | Change |
| --- | --- | --- |
| Load and verify the default model | 71–90 ms | **8.5–13 ms** |
| Memory added by the loaded model | 111–113 MiB | **20 MiB** |
| Encode 100,000 synthetic names, 1 thread / 8 threads | 7.06–7.11 / 2.80–2.88 µs per name | **0.91 / 0.27–0.29 µs** |
| Encode 11,972 ROR names (50 languages), 1 thread / 8 threads | 8.05–8.13 / 3.23–3.60 µs | **1.10–1.14 / 0.32–0.35 µs** |
| Encode one name | 7.7–8.0 µs | **1.2–1.3 µs** |

**End to end.** The [U-003 script](../../benchmarks/comparison/scale.py) (`--retrieval exact`, model load included) and [check_or_add.py](../../benchmarks/comparison/check_or_add.py), two rounds in A B B A order, same wheels and conditions.

| Measure | `main` | Change |
| --- | --- | --- |
| Semantic dedupe, 10,000 names, total | 0.177–0.185 s, 155 MiB | **0.083–0.086 s, 66 MiB** |
| Semantic dedupe, 100,000 names, total | 4.61–4.71 s, 263–264 MiB | **4.28–4.49 s, 196–198 MiB** |
| `add` 100,000 semantic records | 0.50–0.51 s | **0.17–0.18 s** |
| `check_or_add` at 100,000 records, median / p95 | 0.52 / 0.54–0.55 ms | 0.51 / 0.53–0.54 ms |

- **Same results.** Both wheels remove the same records; semantic and hybrid `find`, `group` and `search` over 4,000 ROR and 4,000 synthetic names hash the same, scores included; a snapshot saved by either wheel loads in the other, and their generations are byte for byte identical.
- **Where the time goes.** At 100,000 records the all-pairs scan dominates, so encoding saves 0.3 s of 4.5 s; `check_or_add` scans the partition and encodes one name.
- **Budgets.** `embed.first_encoding` measures 66 ms on `main` and 8.9 ms with the change, now budgeted at 40 ms instead of 200 ms; `embed.encode`, 20,000 descriptions on one thread, 828 ms and 193 ms (41 ms on 8 threads), now budgeted at 400 ms instead of 1,400 ms.
- **Wheel.** Unchanged at 2.0 MiB: `model2vec-rs` and `tokenizers` remain linked for the other tokenizers.

## Large partitions

Three changes to all-pairs reports, `find` and `group`, on partitions of 100,000 records and more. None changes a result.

**Lexical: what a candidate costs.** One search over the synthetic names reads the same share of the index at every size, 13.7% of it at 0.8, so its work grows with the index as expected. Its time grew faster: each entry read took 10.8 ns at 100,000 names and 28 ns at 800,000. Of 13,700 entries read at 100,000 names, 1,800 are records already seen, 4,300 are rejected on their sizes, 7,200 on their signature and 400 on their character counts; about one is scored. Each of these decisions read up to four tables, the partition keys, the sizes, the 48-byte summaries and the records, which no longer fit in the cache beyond 100,000 records.

- **One read per candidate.** The sizes and the signature of a record now sit together in 32 bytes, which decide for 97% of the candidates. The character counts are stored apart, the record is read only for a candidate the bounds admit, and the partition key is not read at all: posting lists are keyed by it.
- **Reads in batches.** These 32 bytes are fetched for 32 candidates before the first is decided, so the fetches of a batch wait for memory together. Batches of 8, 16 and 64 measured 16.7, 13.6 and 11.9 ns per entry at 800,000 names, against 11.8 ns for 32.

One search at 0.8 on one thread, `main` and the change alternated in A B B A order:

| Names in the index | `main`, per entry read | Change, per entry read | `main`, per search | Change, per search |
| --- | --- | --- | --- | --- |
| 100,000 | 10.8 ns | **8.2–8.4 ns** | 148 µs | **112–115 µs** |
| 200,000 | 17.6 ns | **8.1–8.2 ns** | 483 µs | **222–226 µs** |
| 400,000 | 24.4 ns | **8.9 ns** | 1.34 ms | **0.49 ms** |
| 800,000 | 28.2–28.3 ns | **11.7–11.9 ns** | 3.10 ms | **1.29–1.31 ms** |

**Semantic: what a pair costs.** The blocked scan compared half of each row, 64 dimensions, with every query of a block, then skipped the other half for eight queries at a time when none could reach the threshold. Each field is now sketched first ([all pairs](../design/vector-search.md#all-pairs)): 32 coordinates on directions fitted to the data rule out a pair on their own, and only the pairs they admit read the rows. Sketches of 16, 24 and 48 coordinates took 5.0, 2.6 and 3.0 s at 100,000 names, against 2.4 s for 32: fewer coordinates admit too many pairs.

**End to end.** [scale.py](../../benchmarks/comparison/scale.py) with `--retrieval exact`, time of the deduplication alone, one partition, every core. Wheels of 1.0.2 and of the change built the same way, installed outside the source tree; A B B A order, CPython 3.14.7, Apple M2 on battery, from 93% to 70% of charge: the 1.0.2 times are those measured on mains the same day and the day before. [Raw results](../../benchmarks/performance/large-partitions-macos-arm64.jsonl), where `change (5b20a93)` is the change as measured here.

| Names | Lexical, 1.0.2 | Lexical, change | Semantic, 1.0.2 | Semantic, change |
| --- | --- | --- | --- | --- |
| 10,000 | 0.05 s | 0.05–0.06 s | 0.067 s | **0.055–0.059 s** |
| 30,000 | 0.22–0.23 s | **0.20 s** | 0.42–0.43 s | **0.27 s** |
| 100,000 | 1.93 s, 13 s CPU | **1.39–1.40 s**, 9.1 s CPU | 4.21–4.25 s, 30 s CPU | **2.37 s**, 16.5 s CPU |
| 300,000 | 31.1–31.5 s, 219 s CPU | **11.9 s**, 84 s CPU | 38.8–39.1 s, 292 s CPU | **21.7–21.9 s**, 160 s CPU |

**One million names.** [partitions.py](../../benchmarks/comparison/partitions.py) splits them into equal partitions, each with its own names; the time includes loading the model. Two runs of each, one for a single partition.

| Partitions | Lexical, 1.0.2 | Lexical, change | Semantic, 1.0.2 | Semantic, change |
| --- | --- | --- | --- | --- |
| 100 of 10,000 | 6.5 s | **5.5 s** | 6.4–6.6 s | **4.8 s** |
| 10 of 100,000 | 54–56 s | **16–18 s** | 47–49 s | **27–29 s** |
| 1 of 1,000,000 | 833 s | **194 s** | 519 s | **278 s** |

- **Same results.** Every pair of runs removes the same records and finds the same number of pairs. The native engine's whole lexical report hashes the same at 100,000 and 300,000 names. In the tests, sketched and unsketched blocks find the same candidates in the same order, and reports equal the exhaustive oracle.
- **Memory.** A sketch takes 132 bytes per distinct text for the duration of the call: peak memory grows by 11 MiB at 100,000 names and 38 MiB at 300,000. The lexical index keeps its 64 bytes per record. At one million records the peak varies by 150 MiB from run to run with either wheel.
- **Fit of the directions.** The tables above were measured with directions fitted on the second moments of 1,024 rows, a matrix of `d²` values. They are now fitted on 512 sampled rows directly, in time and memory that grow with the dimension `d` only. Measured again on mains with the machine in use, which lengthens wall times for both wheels: the deduplication of 100,000 names takes 16.6–16.7 s of CPU, against 16.5 s with the earlier fit and 30.0 s for 1.0.2 in the same runs; 1.57–1.60 s against 1.57 s at 30,000. With a 256-dimension model, `potion-base-8M`, 30,000 names take 0.34–0.35 s against 0.82–0.86 s for 1.0.2, and 8,300 names, just above the threshold, 55–57 ms against 77 ms.
- **After removals.** Only active records count as pairs, and every row of a field counts against them, so a report over the few records left in a large index builds no sketch.
- **Small reports.** Sketching costs the fit of its directions and 32 projections per row. With 6,000 names in one partition a report takes 22.6 ms with sketches and 22.2 ms without; with 8,000, 33.4 ms against 38.5 ms. Sketches are used from about 8,000 records in a partition.
- **One record at a time.** A lexical `check_or_add` at 100,000 records takes 0.11–0.12 ms at the median and 0.29–0.30 ms at p95, against 0.15 and 0.35–0.36 ms. A semantic one is unchanged at 0.51 ms: it does not use sketches.
- **Native engine, one thread.** Lexical all-pairs takes 6.0 s against 7.7 s at 100,000 names, and 52.7 s against 111.5 s at 300,000.
- **Budgets.** `engine.lexical_search` measures 104 µs at the median and 0.25 ms at p95 at 0.8, against 141–146 µs and 0.30–0.33 ms; the index still builds in 35 ms. No budget changes.
- **What remains.** Both reports stay quadratic in the records of a partition. Lexical time is now bounded by the entries read, a constant share of the partition for these names; semantic time by 32 multiplications per pair.
- **Reproduce.** `cargo run --release -p univo-engine --example lexical_all_pairs -- names.txt 300000 8`, with the names of `scale.py`, one per line; `python -I benchmarks/comparison/partitions.py --mode semantic --records 1000000 --partitions 10 --model-path $MODEL`.

## Int8 sketches

Semantic all-pairs reports ran on SSE2 instructions on every x86-64 CPU. On those with AVX2, the sketch of a row is now 62 int8 coordinates instead of 32 `f32` ones, compared with 32 queries at a time ([all pairs](../design/vector-search.md#all-pairs)). Reports are the same, scores included; other CPUs, arm64 among them, run what they ran.

AMD Ryzen 7 5800X3D (8 cores, 16 threads, 96 MiB of L3), 15 GiB RAM, Linux 7.0, CPython 3.13, Rust 1.99.1, portable release builds. Synthetic names of [scale.py](../../benchmarks/comparison/scale.py), one partition, every core, default model already loaded: time of `find` at 0.8 alone, three alternated runs of each. [Raw results](../../benchmarks/performance/int8-sketches-linux-x86_64.jsonl).

| Names | Before | Int8 sketches | Peak memory, before | Peak memory, int8 |
| --- | --- | --- | --- | --- |
| 100,000 | 1.75–1.82 s | **0.56–0.57 s** | 194–195 MiB | 199 MiB |
| 300,000 | 14.2–14.3 s | **3.04–3.06 s** | 494–495 MiB | 489–490 MiB |

- **Small reports.** Fitting 62 directions costs more than 32, but the scan makes up for it from the 8,192 records at which sketches start: medians of 39 ms against 41–43 ms at 8,500 names, 41–42 ms against 49 ms at 10,000, 77–81 ms against 118–125 ms at 20,000.
- **Two stages.** The first 34 directions alone rule out most groups of 32 queries; the other 28 leave few pairs beyond those that match.
- **What remains.** The scan is still quadratic: one run at 1,000,000 names took 25.8 s. This CPU's cache holds the sketches of 1,000,000 names; one with less cache would wait for memory more.
- **Not measured.** CPUs with AVX2 and a smaller cache, Intel CPUs, and AVX-512, which is not used.

## Parallel preparation of the records

Outside the scan, a report over 100,000 names spent about 0.25 s before comparing anything: encoding (157 ms) used at most four threads per batch of 1,024 texts and quantized the vectors on one, and records were normalized one by one with the interpreter held (58 ms). Batches are now encoded and quantized in parallel, in place in the index's own buffer, and records are normalized in parallel with the interpreter released.

Same machine, names and method as [int8 sketches](#int8-sketches); `find` at 0.8, `before` being the commit of int8 sketches; five alternated runs of each, three at 300,000. The pairs are the same. [Raw results](../../benchmarks/performance/input-preparation-linux-x86_64.jsonl).

| Names | Mode | Before | After | Peak memory, before | Peak memory, after |
| --- | --- | --- | --- | --- | --- |
| 10,000 | semantic | 49–51 ms | **35–37 ms** | 59 MiB | 58–60 MiB |
| 100,000 | semantic | 0.56–0.57 s | **0.40–0.41 s** | 199 MiB | 198–199 MiB |
| 300,000 | semantic | 3.03 s | **2.57–2.58 s** | 490–491 MiB | 484–487 MiB |
| 100,000 | lexical | 1.07–1.08 s | **0.99–1.00 s** | 141–142 MiB | 141–142 MiB |

- **Who frees the copies.** Workers that freed the Python values copied by the calling thread waited for the lock of its heap: preparing 100,000 names took 58 ms instead of 7 ms. The calling thread frees them.
- **Unchanged.** With one thread, 5,000 records take as long as before, and so do a report over two records and a single search.
- **What remains.** For 100,000 names, about 20 ms to copy the Python values, 35–45 ms to encode, 20 ms for the ID and exact indexes, 45 ms for the trigram index of a lexical field, all but the encoding on one thread. The scan is still quadratic: one run at 1,000,000 names took 23.6 s.

## Lexical all-pairs join

A lexical report searched the trigram index once per record. At 300,000 names each search read 41,500 entries, 18,000 distinct records, to score six: reading and rejecting them took 97% of the time. `find` and `group` now file every record under the keys its matches must share with it, for the threshold of the report ([all pairs](../design/lexical-search.md#all-pairs)). The matches are the same, scores included.

Same machine, names and method as [int8 sketches](#int8-sketches); lexical `find` at 0.8, `before` being the parent commit; three alternated runs of each, at 1,000,000 one before and two after. [Raw results](../../benchmarks/performance/lexical-join-linux-x86_64.jsonl).

| Names | Before | After | Peak memory, before | Peak memory, after |
| --- | --- | --- | --- | --- |
| 10,000 | 32–33 ms | **26–30 ms** | 32 MiB | 33–34 MiB |
| 100,000 | 1.00–1.06 s | **0.30–0.32 s** | 141–142 MiB | 151 MiB |
| 300,000 | 7.67–7.93 s | **1.36–1.38 s** | 390–392 MiB | 403–404 MiB |
| 1,000,000 | 83.8 s | **10.8 s** | 1,268 MiB | 1,265–1,266 MiB |

- **Recall.** The planted pairs found stay at 73–74%: the join finds what the score accepts, no more.
- **Other thresholds and texts.** Best of three on 30,000 names, two alternated runs: 2.30 s to 1.52 s at 0.6, 0.61 to 0.25 s at 0.7, 56 to 41 ms at 0.9; 0.89 to 0.29 s at 0.8 on one thread. 20,000 texts of 8 to 12 words: 183 to 115 ms.
- **No gain.** Reports whose partitions hold fewer than 4,000 records, and texts of more than about 160 trigrams, search the index as before. 5,000 texts of 40 to 60 words took 0–7% longer from one series of runs to another, partitions of 300 records 0–5%.
- **Memory.** The keys add 10 to 14 MiB to the peak at 100,000 and 300,000 names.
- **Bits.** The signatures of candidates are compared 32 at a time, with `popcnt` on the x86-64 CPUs that have it, detected at run time.
- **What remains.** The keys of these names, made of 30 syllables, are shared by a number of records that grows with the partition: the time is still quadratic, with a constant about eight times smaller. 20,000 texts of 40 to 60 words take 14 s.
- **Not measured.** Other CPUs, arm64 among them, and real names.

## Pairs by value

`find` by probability searched the trigram index from every record, for each field. On 100,000 persons with six text fields it took 19 s, and its cost was quadratic. It now reads the distinct values of the fields and lets each record choose the cheapest evidence that loses no pair ([method](../design/search.md#pairs-by-value)). Pairs, scores and probabilities are the same from a minimum probability of about 0.3 (lower ones search record by record since the fix of a lost-pair defect), compared by a digest at 20,000 and 100,000 persons and on the [record datasets](../benchmarks.md#record-datasets) `historical_50k` and `febrl3`.

Synthetic persons: first name, surname, birth date, postcode, city and email, all lexical. Names and cities, with their frequencies, come from `historical_50k` and `febrl3`, with a synthetic tail of surnames; one record in five copies an earlier one with one to three fields damaged or missing. Ryzen 7 5800X3D, 16 threads, Python 3.13. Times go from a PyArrow table in memory to the pairs in Python. Splink 5.0.0 runs on DuckDB, with the comparisons and training of its `historical_50k` example and eight blocking rules on two fields or the email. Pairs of probability 0.9 or more; three runs at 100,000 and 300,000, two at 1,000,000, alternated. [Raw results](../../benchmarks/performance/pairs-by-value-linux-x86_64.jsonl).

| Persons | Tool | Time | Peak memory | Planted recall | Precision |
| --- | --- | --- | --- | --- | --- |
| 100,000 | Univo, before (1 run) | 19.4 s | 635 MiB | 0.988 | 0.974 |
| 100,000 | Univo | **3.1–3.3 s** | 639–645 MiB | 0.988 | 0.974 |
| 100,000 | Splink, 1e7 pairs | 14.2–14.5 s | 617–657 MiB | 0.969 | 0.831 |
| 300,000 | Univo | 16.7–17.4 s | 1,542–1,579 MiB | 0.983 | 0.973 |
| 300,000 | Splink | **15.0–15.2 s** | 1,085–1,140 MiB | 0.966 | 0.687 |
| 1,000,000 | Univo | **13.6 s** | 4,633–4,687 MiB | 0.958 | 0.999 |
| 1,000,000 | Splink | 18.7–18.8 s | 4,122–4,165 MiB | 0.964 | 0.525 |

- **Most of Splink's time here is one setting.** These runs draw 1e7 pairs to learn chance agreement. With its default of 1e6, it takes 3.0 s, 3.7 s and 7.3–7.8 s, for about the same quality at the first two sizes: Univo is level with it at 100,000 and slower beyond. GoldenMatch, with fields and blocking set, is faster than both at 100,000. See the [comparison at larger sizes](../benchmarks.md#larger-sizes-on-linux).
- **Unstable at 1,000,000**, until the [next section](#weights-at-a-million-records). On a second sample of the same generator, the weights learned are poor: at 0.99, 93 s and a precision of 0.60. The figures above are those of one lucky sample. A record there has tens of thousands of candidates that share only a city or a first name, and true pairs are too rare among those the weights are learned from.
- **Splink's threshold.** At 1,000,000, a stricter minimum helps its precision: 0.950 of recall at 0.954 of precision from a probability of 0.995, 0.938 at 0.990 from 0.999.
- **Slower than Splink at 300,000**, and slower than Univo itself at 1,000,000: the weights learned there ask for the similar postcodes and emails, whose values are nearly all distinct and slow to join.
- **Memory.** Univo uses more than Splink at 1,000,000, most of it for the prepared records and the trigram indexes.
- **Real records.** On the halves of `historical_50k`, 2.1–2.8 s instead of 2.5–3.8 s.
- **Not measured.** 1,000,000 persons before the change, and other shapes of records.

## Weights at a million records

On 1,000,000 persons, one of two samples of the same generator learned that a close city weighs more than an equal one, and its report was both slow and wrong. The weights come from the candidates of 1,024 records, split in two classes by expectation maximisation. There, a record has thousands of candidates that share a city or a first name for each one that is the same person, and the class sought, which started as three candidates in ten, filled with them.

- **Method.** The combinations of levels of every candidate were written once for 100,000 persons (three samples), 1,000,000 persons, `historical_50k` and `febrl3`, and the split was run on them from several starts, on all of the candidates, on those the least likely by chance, and with the true pairs thinned to a hundredth to imitate rare duplicates.
- **Result.** Starting from one candidate in a thousand, with every candidate, gave the same weights on every sample, down to about one duplicate in 500 records on persons. Starting from three in ten failed on the 1,000,000 persons with every candidate, and, with the least likely ones only, once duplicates were thinned to one record in 20 to 50. Keeping only the least likely candidates was no better, and worse on `historical_50k` with rare duplicates; that dataset thinned to a hundredth defeats every variant. The start was chosen on these, and the reports checked on validation halves.
- **Correct weights made the report slow**, because the evidence they ask for was the slowest to read: 47 s of 94 s went to joining postcodes at 0.7, most of it for the 2% of records with an unusual set of missing fields, and 17 s to 650 million pairs of equal values, at several cache misses each. Records now choose what they read for each class of other records, count what different fields take away, and compare lists by blocks ([method](../design/search.md#pairs-by-value)). The report is the same, by a digest of its pairs, scores and probabilities on three samples of 100,000 persons and two of 1,000,000, where the correct weights alone took 105 s and 103 s.

Same machine, data and program as above, at a minimum of 0.99. Medians of three alternated runs at 100,000 and 300,000; one run per version and sample at 1,000,000, where two earlier runs of the second sample, on nearly the same code, took 43.9 and 44.9 s. [Raw results](../../benchmarks/performance/learned-weights-linux-x86_64.jsonl).

| Persons | Version | Time | Peak memory | Planted recall | Precision | F1 |
| --- | --- | --- | --- | --- | --- | --- |
| 100,000 | before | 2.75 s | 635 MiB | 0.979 | 0.994 | 0.987 |
| 100,000 | after | 2.72 s | 634 MiB | 0.979 | 0.997 | 0.988 |
| 300,000 | before | 10.9 s | 1,538 MiB | 0.974 | 0.995 | 0.984 |
| 300,000 | after | **9.4 s** | 1,548 MiB | 0.976 | 0.993 | 0.984 |
| 1,000,000, first sample | before | **12.8 s** | 4,599 MiB | 0.937 | 1.000 | 0.967 |
| 1,000,000, first sample | after | 51.9 s | 4,735 MiB | 0.972 | 0.988 | **0.980** |
| 1,000,000, second sample | before | 96.7 s | 5,537 MiB | 0.974 | 0.604 | 0.746 |
| 1,000,000, second sample | after | **44.2 s** | 4,798 MiB | 0.972 | 0.989 | **0.980** |

- **Slower on the first sample.** Its former weights were wrong too, in a way that left little to read and lost 3.5 points of recall.
- **Real records.** `febrl3` and `febrl4` are unchanged. On `historical_50k`, F1 on pairs goes from 0.8808 to 0.8812 on the validation half and from 0.8790 to 0.8775 on the test half; on entities, from 0.9201 to 0.9211 and 0.9222 on both.
- **Left.** In an instrumented run of 45 s, 34 s went to finding and comparing pairs, 23 s of them through alike values: 9 s for dates, which nearly all resemble hundreds of others, and 6 s for postcodes. The rest is reading, adding and learning.
- **Not measured.** Rare duplicates in whole reports: they were only imitated on the counts. Few fields whose values are often altered can still mislead the split.

## Long texts

A lexical report on 100,000 news articles took 25 s, all of it in finding pairs. Each text of about 190 trigrams looked up its 40 rarest, and each of those was held by hundreds of other texts: 17,000 entries per text, each a cache miss.

- **Method.** The pairs of texts of more than 48 trigrams are found by keys of several trigrams each ([design](../design/lexical-search.md#all-pairs)). A prototype counted the pairs that share a key on the same texts before any change to the engine: 25 per text instead of 17,000 at 0.8, 900 to 4,300 by shape instead of 48,000 at 0.7, and no gain at 0.6 with the smallest shapes, hence the choice of shapes.
- **Same result.** A hash of every pair and score is equal before and after on 17 shapes of names and texts, eight more of long texts, mixed lengths, copies, templates and a long field by probability, AG News at 100,000 at 0.8 and at 20,000 at 0.6 and 0.7, and three sizes of persons by probability.
- **Lists built on demand.** `find` and `group` no longer build the posting lists of their index when nothing searches it: 0.61 s to 0.18 s of `add` at 100,000 texts, and 78 MiB less. Learning weights does search it: the lists are then built one field per thread.
- **At every size.** The join was kept for partitions of 4,000 records on average; without the lists to build it pays from the smallest measured, 250 records. 30,000 names in 100 partitions take about half as long.

Ryzen 7 5800X3D, 16 threads, release wheels alternated, times of the whole report from Python records. Medians of three runs, two to four at 1,000,000; one before the change on texts, from the [previous campaign](../benchmarks.md#larger-sizes-on-linux). [Raw results](../../benchmarks/performance/long-texts-linux-x86_64.jsonl).

| Report at 0.8 | Records | Before | After |
| --- | --- | --- | --- |
| News texts | 100,000 | 26 s | **0.45 s**, 335 MiB |
| News texts, halves joined | 300,000 | 382 s | **1.4 s**, 1,123 MiB |
| News texts, halves joined | 1,000,000 | not run | **6.2–6.5 s**, 3,143 MiB |
| Place names | 100,000 | 0.27 s, 235 MiB | **0.22 s**, 224 MiB |
| Place names | 1,000,000 | 6.3 s, 1,714 MiB | **5.8 s**, 1,622 MiB |
| Synthetic names | 100,000 | 0.31 s, 154 MiB | **0.27 s**, 142 MiB |
| Synthetic names | 1,000,000 | 10.9 s, 1,296 MiB | **10.5 s**, 1,181 MiB |

- **Persons by probability** are as fast as before: 2.84 and 2.82 s at 100,000, 9.9 and 9.8 s at 300,000, 54.7 and 53.6 s at 1,000,000 (one run). A long field helps more: 13,000 records with an article each go from 3.8 s to 0.6 s, timed once.
- **Tried and not kept.** Sorting keys by counting, and copying the parts of a group next to each other before reading them: at most 5%, for more memory and code.
- **Wheel.** 2.345 to 2.371 MiB (+27 KiB) on Linux x86-64.
- **Left.** Thousands of copies of one text still cost what they did: 20 s for 4,000 among 8,000, which makes eight million pairs. Below 0.7 the work still grows with the square of the records.

## Tables instead of dicts

Reading persons of six fields into a temporary index, from a PyArrow table in memory: `to_pylist` then the dicts, or the table itself. Ryzen 7 5800X3D, Linux, Python 3.12, PyArrow 27, medians of three alternated runs, another program using one core. Peak memory is that of the process, table included.

| Records | dicts | table | peak, dicts | peak, table |
| --- | --- | --- | --- | --- |
| 100,000 | 0.45 s | 0.30 s | 487 MiB | 427 MiB |
| 1,000,000 | 5.13 s | 3.45 s | 3,073 MiB | 2,511 MiB |

The values are converted by the workers without the interpreter, one row at a time. What remains is mostly the index itself, built by one thread. The data is synthetic. Dicts take the same time as before the change (5.19 s at 1,000,000).

## Short codes and compact texts

At 1,000,000 persons, most of the time of `find` by probability went to dates and postcodes: their segments of two or three characters are each shared by thousands of values, and each comparison of two values followed pointers into two records. Three changes, none of which alters a pair, a score or a weight:
- **Short codes** are joined by what is left of them without a few characters, when a sample says that segments would read far more ([method](../design/lexical-search.md#all-pairs)).
- **Values are compared from compact copies** of the short ASCII texts of each field, also to discard a pair before its full comparison ([method](../design/search.md#pairs-by-value)).
- **Posting lists** built to learn the weights are freed before the pairs are read.

Same machine, persons and settings as [above](#weights-at-a-million-records), but read from the table itself in both versions. Medians of three alternated runs, one per version for the second sample; another program used about one core. [Raw results](../../benchmarks/performance/short-codes-linux-x86_64.jsonl).

| Data | Records | before | after | peak, before | peak, after |
| --- | --- | --- | --- | --- | --- |
| Persons | 100,000 | 2.62 s | **2.24 s** | 575 MiB | 568 MiB |
| Persons | 300,000 | 9.32 s | **6.57 s** | 1,336 MiB | 1,409 MiB |
| Persons, first sample | 1,000,000 | 52.3 s | **27.6 s** | 4,272 MiB | 3,960 MiB |
| Persons, second sample | 1,000,000 | 43.6 s | **27.0 s** | 4,128 MiB | 3,922 MiB |
| Synthetic names, score 0.8 | 1,000,000 | 11.0 s | 10.6 s | 1,182 MiB | 1,182 MiB |
| Place names, score 0.8 | 1,000,000 | 5.9 s | 5.9 s | 1,624 MiB | 1,620 MiB |

- **Same reports.** Digests of the pairs, scores, probabilities and weights are equal on every sample of persons, and on `historical_50k`, `febrl3` and `febrl4` at 0.5 and 0.99. The pairs of 17 shapes of names and texts and eight of long texts are equal too.
- **No gain on real records.** `historical_50k`, eight fields, takes 5.3 s at 0.5 and 4.8–4.9 s at 0.99 before and after (medians of three): few of its values are short codes.
- **Memory.** The copies cost up to 5% at 300,000 persons; at 1,000,000 the lists freed are worth more.
- **Wheel.** 2.394 to 2.407 MiB (+13.5 KiB) on Linux x86-64.
- **Left.** Still slower than Splink from 300,000 persons, about four times at 1,000,000, and the work still grows faster than the records. Lists of equal cities or first names are read whole, for pairs that must agree elsewhere too.
- **Not measured.** Other CPUs.

## Known alike values

At 1,000,000 persons, 18 s of the 27 s of `find` by probability went to finding pairs: 7.6 s to joining postcodes at 0.7, and most of the rest to comparing the records of common cities and names, at 184 bytes and about 100 ns of one thread per pair. Four changes, none of which alters a pair, a score or a weight ([method](../design/search.md#pairs-by-value)):
- **Alike values are found first.** All the likenesses of first names, surnames and cities are 6.4 million entries, less than 60 MB. A record marks those of its own values and reads the level of these fields from numbers, not from texts.
- **Texts are bounded by level.** Two emails of one domain may always be partly alike; that they cannot be close was not used. A level an earlier lane reads now rules a pair out too.
- **Pairs are found from the rarer class.** For the 0.6% of records with an unusual set of missing fields, 300,000 others searched partly alike dates. Those few records now search them.
- **Bits left out are summed exactly.** Rounding them up lost up to 2.3 bits over six fields, where the cheapest choice had 2.2 to spare.

With comparing cheap, few records ask for postcodes that are partly alike: more pairs are compared, 1.6 billion instead of 0.74, in less time.

Same machine, persons and settings as [above](#short-codes-and-compact-texts). Medians of three alternated runs, two at 1,000,000; another program used about one core at the smaller sizes. [Raw results](../../benchmarks/performance/alike-values-linux-x86_64.jsonl).

| Persons | Before | After | Peak, before | Peak, after |
| --- | --- | --- | --- | --- |
| 100,000 | 2.23 s | **1.88 s** | 575 MiB | 585 MiB |
| 300,000 | 6.62 s | **5.83 s** | 1,346 MiB | 1,370 MiB |
| 1,000,000, first sample | 27.2 s | **18.3 s** | 4,148 MiB | 4,074 MiB |
| 1,000,000, second sample | 26.3 s | **18.2 s** | 4,206 MiB | 4,064 MiB |

- **Same reports.** Digests of the pairs, scores, probabilities and weights are equal on every sample above, and those of `historical_50k`, `febrl3` and `febrl4` at 0.5 and 0.99.
- **No gain measured on real records.** `historical_50k` was run for its results; its times before and after were not compared by alternated runs.
- **Cost of joins.** The cost of reading an entry of a join, against a pair, was chosen by timing 0.5 to 6 at three sizes: from 1.5, times hardly change.
- **Memory.** Up to 2% more at 100,000 and 300,000 persons.
- **Wheel.** 2.250 to 2.267 MiB (+17 KiB) on Linux x86-64.
- **Left.** At 1,000,000, Splink is still 2.4 times faster. About 5 s are spent adding the records, by one thread for most of it, 3 s learning the weights and 10 s on the pairs, whose number still grows with the square of the records.

## Indexing and learning for a report

At 1,000,000 persons, `find` by probability spent about 8 of its 18 s outside the pairs: 2.6 s indexing, by one thread for all of it, and most of the rest building every posting list of six fields so that 1,024 sampled records could search them. The pairs, scores and weights are the same after these changes:
- **Lists of the sample only.** Only the trigrams of the sampled records are listed, each list cut after the 4,096 entries a search may read of it: 0.9 s becomes 0.5 s or less, and 0.3 to 0.4 GiB less are held.
- **Levels before similarities.** Learning needs to know whether two values are equal, close, partly alike or different. The bounds of the lexical index tell most different texts without comparing them, and a value met again for the same record is not compared again.
- **Records counted once.** The active records of a partition were counted again for each sampled record, a billion steps.
- **Indexing in parallel.** Signatures, sizes and acronyms are computed on the Finder's worker pool from 512 records, as preparation already was. The explanations of the matches are too.

Same machine, persons and settings as [above](#known-alike-values). Medians of three alternated runs, two for `historical_50k`, whose peak was not measured; another program used about half a core. [Raw results](../../benchmarks/performance/learning-lists-linux-x86_64.jsonl).

| Records | Before | After | Peak, before | Peak, after |
| --- | --- | --- | --- | --- |
| Persons, 10,000 | 0.47 s | **0.38 s** | 177 MiB | 175 MiB |
| Persons, 100,000 | 1.98 s | **1.39 s** | 586 MiB | 538 MiB |
| Persons, 300,000 | 5.81 s | **4.51 s** | 1,356 MiB | 1,227 MiB |
| Persons, 1,000,000, first sample | 18.2 s | **14.7 s** | 4,014 MiB | 3,595 MiB |
| Persons, 1,000,000, second sample | 18.2 s | **14.7 s** | 4,041 MiB | 3,579 MiB |
| `historical_50k`, 50,578 real persons, at 0.99 | 4.6 s | **3.6 s** | | |

- **Same reports.** Digests of the pairs, scores, probabilities and weights are equal on every sample above and on `febrl3` and `febrl4`, at 0.5 and 0.99 for the record datasets. So are those of `find` by score on 22 shapes of names and texts, whose times do not change.
- **Wheel.** 2.267 to 2.303 MiB (+37 KiB) on Linux x86-64.
- **Left.** Splink takes 7.7 s at 1,000,000: still 1.9 times faster. About 10 of the 14.7 s are the pairs, whose number grows with the square of the records.

## Two fields at once

Reading persons by probability compared every pair of records that share a common city or first name, 1.6 billion at 1,000,000 and 5.6 at 2,000,000. Sharing that value is never enough for a pair, so a record now looks for a second field in common inside those long lists ([method](../design/search.md#pairs-by-value)). The pairs, scores, probabilities and weights are the same.

- **Long lists** of equal or alike values are read through a second field when that costs less.
- **Short lists** of the values alike a common one, mostly its misspellings, are copied together before they are compared: at 1,000,000, tens of millions of them held one record each, read from its own place in memory.
- **Alike values** are kept up to 16 per record instead of 8. At 2,000,000, postcodes went just over 8 and were searched twice.
- **Partial likenesses** cost more to search than estimated: records ask for them less often.
- **Buffers** are shared between tasks, one set per thread, where each part of the work had its own.
- **The temporary index** of `find` and `group` is freed once its report is read, before Python builds the matches: this is where the peak was.

Same machine, persons and settings as [above](#known-alike-values). Medians of three alternated runs, two at 2,000,000, one for the second sample; another program used about half a core. [Raw results](../../benchmarks/performance/second-fields-linux-x86_64.jsonl).

| Persons | Before | After | Pairs compared, before | Pairs compared, after | Peak, before | Peak, after |
| --- | --- | --- | --- | --- | --- | --- |
| 100,000 | 1.32 s | 1.33 s | 22 million | 25 million | 535 MiB | 517 MiB |
| 300,000 | 4.51 s | **4.03 s** | 100 million | 146 million | 1,222 MiB | 1,159 MiB |
| 1,000,000, first sample | 14.7 s | **13.7 s** | 1,644 million | 586 million | 3,638 MiB | 3,182 MiB |
| 1,000,000, second sample | 14.6 s | **13.6 s** | 1,664 million | 553 million | 3,630 MiB | 3,233 MiB |
| 2,000,000 | 40.9 s | **34.7 s** | 5,613 million | 1,729 million | 6,811 MiB | 6,118 MiB |

- **Same reports.** Digests are equal on every row, on another sample of 300,000 (3.9 s in both versions), and on `historical_50k`, `febrl3` and `febrl4` at 0.5 and 0.99, whose times do not change.
- **By score.** Same pairs for `find` on synthetic names, medians of three: 0.27 s in both versions at 100,000, with 128 MiB instead of 139; at 1,000,000, 11.0 s instead of 10.8, 2% slower for a reason not found, with 1,089 MiB instead of 1,148. By meaning, 0.41 s in both at 100,000.
- **Tried and left out.** Searching the values in the order of their texts, for neighbours to read the same entries: no gain, the time is not spent waiting for memory. Costs three times lower or higher than those chosen: at most 3% apart.
- **Wheel.** 2.335 to 2.354 MiB (+20 KiB) on Linux x86-64.
- **Left.** Twice the records still take 2.5 times as long. At 1,000,000, about 7.5 s are the pairs: 3 s to find the alike values, surnames and postcodes above all, and 3.5 s to compare. Splink takes 7.7 s in all. Memory, more than 3 KiB per record, is what keeps 10,000,000 out of reach.

## Linking two sources

`link` reads the pairs across two sources only. Before it, one could `add` a source and `search` each record of the other, or give both to `find` and keep the pairs across them. Ryzen 7 5800X3D, 16 threads, another program using about one of them.

**By score**, distinct GeoNames names, those of the smaller source with one in five an edited copy of a name of the other, at 0.8; best of two runs for `link`, one for the loop. Same pairs in both.

| Left | Right | `add`, then `search` for each | `link` |
| --- | --- | --- | --- |
| 1,000 | 100,000 | 0.17 s | 0.11 s |
| 100,000 | 1,000 | 1.04 s | 0.11 s |
| 50,000 | 50,000 | 1.63 s | 0.13 s |

**By probability**, persons of the [comparison](../benchmarks.md#larger-sizes-on-linux) in two halves, at 0.99:

| Records in both | `find` on all of them, pairs inside a source included | `link` |
| --- | --- | --- |
| 300,000 | 4.0 s, 146 million pairs read | 3.3 s, 69 million |
| 1,000,000 | 14.1 s | 11.3 s, 331 million |

- **Weights learned across the sources.** On Febrl 4, whose sources hold no duplicate, a pair needs 1 bit less than when both are taken as one list: -11.3 instead of -12.3. At a probability of 0.9, F1 is 0.995 instead of 0.990 on the validation half, and 0.995 for both on the test half.
- **Same pairs as the reference.** `link` equals `exhaustive=True`, and `find` on both lists for scores, on 215 random datasets of names, long texts, edit distance, records and probabilities, and on 30 by meaning.
- **Other calls unchanged.** `find` gives the same digests on 17 shapes of names and texts, on `historical_50k` and on `febrl4`, in the same times, and 300,000 persons take 4.0 s in both versions.
- **Wheel.** 2,471,863 to 2,476,480 bytes (+4.5 KiB) on Linux x86-64.
- **Left.** At 1,000,000, Splink takes 6.4 s. Half the pairs are gone but not half the time: alike values are still looked for inside each source too, and the records are numbered and sorted as before.

## Edit distance at any length

`Text(mode="edit")` compares by edit distance alone. Its pairs above 64 characters have [a join of their own](../design/lexical-search.md#all-pairs). `find` at 0.85 and 0.9 on the data of the [comparison](../benchmarks.md#larger-sizes-on-linux), Ryzen 7 5800X3D, 16 threads; medians of three runs, two at 1,000,000, alternated with the lexical mode. [Raw results](../../benchmarks/comparison/results/large-edit-linux-x86_64.jsonl).

| Records | Edit, 0.85 | Edit, 0.9 | Lexical, 0.8 | Peak, edit 0.85 | Peak, lexical |
| --- | --- | --- | --- | --- | --- |
| Synthetic names, 100,000 | 0.16 s | | 0.27 s | 145 MiB | 144 MiB |
| Synthetic names, 1,000,000 | 2.5 s | | 11.0 s | 1,288 MiB | 1,170 MiB |
| Places, 100,000 | 0.17 s | | 0.22 s | 231 MiB | 240 MiB |
| Places, 1,000,000 | 3.9 s | | 6.0 s | 1,676 MiB | 1,638 MiB |
| News texts, 100,000 | 0.84 s | 0.49 s | 0.44 s | 408 MiB | 339 MiB |
| News texts, 300,000 | 4.2 s | 1.5 s | 1.4 s | 1,355 MiB | 1,116 MiB |
| News texts, 1,000,000 | 34 s | 6.9 s | 5.9 s | 3,866 MiB | 3,129 MiB |

- **What each filter gives**, on 100,000 news texts at 0.85, one run each: 1.13 s with one substring in common; 32.7 million pairs to verify instead of 56 once the shift is bounded with both lengths; 3.1 million with two in common; 0.80 s in the end, with counts in a table rather than sorted.
- **Tried and left out.** Filing a substring with its range of positions: 192 million entries read instead of 227, but more lists to look up, and no time gained at 0.85, while the join took a third longer at 0.9. Three or four in common: more to read than it spares to verify.
- **Same results.** Every pair is the one that comparing all of them gives, on families of up to 1,120 characters. The other modes return the same pairs as before on 17 shapes of names and texts, in the same time.
- **Wheel.** 2.303 to 2.335 MiB (+32 KiB) on Linux x86-64.
- **Left.** The entries read still grow with the square of the records, and at 0.85 there are seven times as many as at 0.9: at 1,000,000, Rensa's approximate candidates take 22 s.

### Longer texts

The first version was measured on texts of about 240 characters only. A review found two cliffs. Above 420 characters, 0.85 allows more than 63 edits, and every cell of the distance was then computed, without stopping: slower than RapidFuzz comparing every pair, on 2,000 characters. And one text of 32,768 characters or more left all the others without a join. The distance now computes the cells that the edits allowed can reach, and stops when no path can stay within; texts that long are compared apart. AG News articles joined and cut, one in ten an edited copy, at 0.85, same machine, medians of three alternated runs, same number of pairs. [Raw results](../../benchmarks/performance/edit-bands-linux-x86_64.jsonl).

| Texts | Before | After |
| --- | --- | --- |
| 20,000 news texts | 0.13 s | 0.12 s |
| The same, and one of about 35,000 characters | 0.83 s | 0.12 s |
| 5,000 of 450 characters | 0.23 s | 0.11 s |
| 5,000 of 600 characters | 0.50 s | 0.16 s |
| 5,000 of 1,000 characters | 3.6 s | 0.48 s |
| 5,000 of 2,000 characters | 95 s (1 run) | 4.9 s |
| 20,000 news texts, at 0.75 | not measured | 4.5 s |

- **Wheel.** 2,468,181 to 2,471,782 bytes (+3.5 KiB) on Linux x86-64.
- **Left.** Long texts and low minimums are still far slower than in the default mode. Texts made from one template, most of which match, have their distance computed three times: 1,000 of 1,100 characters, 294,000 matches, take 8.6 s, on one thread because the records are few.

## Values shared by records

A report prepares each repeated text once, and its temporary index keeps no table of IDs and lists only the records whose fingerprint comes back ([exact index](../design/exact-index.md)). Linux x86-64, 16 threads, release wheels, no model, alternated runs, one other process using about one core. Median time and peak memory of the process, input included. [Raw results](../../benchmarks/performance/shared-values-linux-x86_64.jsonl).

| Data | Runs of each | Time before | Time after | Peak before | Peak after |
| --- | --- | --- | --- | --- | --- |
| Synthetic persons, by probability, 100,000 | 3 | 1.39 s | 1.33 s | 525 MiB | 453 MiB |
| Synthetic persons, by probability, 300,000 | 3 | 4.24 s | 3.98 s | 1,192 MiB | 962 MiB |
| Synthetic persons, by probability, 1,000,000 | 2 | 13.7 s | 13.1 s | 3,211 MiB | 2,260 MiB |
| News texts, semantic, 50,000 | 4 | 0.22 s | 0.22 s | 142 MiB | 140 MiB |
| Places, lexical, 300,000 | 3 | 0.67 s | 0.64 s | 337 MiB | 303 MiB |
| Synthetic names, edit, 100,000 | 3 | 0.14 s | 0.13 s | 124 MiB | 128 MiB |
| Synthetic names, edit, 1,000,000 | 2 | 2.16 s | 2.00 s | 1,064 MiB | 994 MiB |
| Synthetic names, lexical, 100,000 | 3 | 0.26 s | 0.25 s | 129 MiB | 127 MiB |
| Synthetic names, lexical, 1,000,000 | 2 | 10.6 s | 10.3 s | 1,076 MiB | 938 MiB |

- **Where it helps.** Records whose cities, dates and first names come back. A field of different texts gains only what the index no longer keeps: 100,000 names in edit mode take 4 MiB more, not explained.
- **When texts do not come back.** A field is left alone early when fewer than two of its first 128 texts, in each of 64 parts, had been met. With one later check only, at 1,024, 50,000 news texts by meaning took 3 to 5% longer and 3 to 7 MiB more than before.
- **Same results.** Equal pairs, scores and probabilities on every row above, on 17 shapes of names, 8 of long texts (the best 300,000 pairs and the count of all), historical_50k, febrl3 and febrl4.
- **Wheel.** 2,476,482 to 2,484,364 bytes (+7.7 KiB) on Linux x86-64.
- **Left.** About 2,000 bytes per person at the peak, above the input: [10 million do not fit yet](../design/large-reports.md).

## Memory of large reports

The bounds of a search are kept once for the records that share a prepared text, trigrams of characters below U+0400 take 4 bytes instead of 8, memory freed between the steps of a report on 131,072 records or more goes back to the system, and the matches of a report share their strings. Linux x86-64, 16 threads, release wheels, no model, three alternated runs of each, one other process using about one core. Median time and peak memory of the process, input included. [Raw results](../../benchmarks/performance/report-memory-linux-x86_64.jsonl).

| Data | Time before | Time after | Peak before | Peak after |
| --- | --- | --- | --- | --- |
| Synthetic persons, by probability, 100,000 | 1.24 s | 1.17 s | 452 MiB | 405 MiB |
| Synthetic persons, by probability, 300,000 | 3.81 s | 3.50 s | 959 MiB | 704 MiB |
| Synthetic persons, by probability, 1,000,000 | 13.2 s | 12.3 s | 2,285 MiB | 1,830 MiB |
| Places, lexical, 300,000 | 0.62 s | 0.60 s | 303 MiB | 285 MiB |
| Synthetic names, edit, 100,000 | 0.131 s | 0.121 s | 129 MiB | 116 MiB |
| Synthetic names, edit, 1,000,000 | 2.01 s | 1.72 s | 996 MiB | 817 MiB |
| Synthetic names, lexical, 100,000 | 0.238 s | 0.235 s | 127 MiB | 116 MiB |
| Synthetic names, lexical, 1,000,000 | 10.37 s | 10.45 s | 938 MiB | 857 MiB |

- **One loss.** A million names in lexical mode take 0.8% longer. The cause was not looked for further; giving the memory back takes part of it.
- **After the report.** With 1,000,000 persons, a separate run of the native report kept 1,864 MiB in the process at its end, 1,097 after one call to `malloc_trim`, which took 57 ms. Before, that memory stayed with the process of the caller. Other systems than Linux with glibc are not measured, and are left as they were.
- **Same results.** Equal pairs, scores and probabilities on every row above, on 17 shapes of names, 8 of long texts (the best 300,000 pairs and the count of all), historical_50k, febrl3 and febrl4.
- **Wheel.** 2,484,367 to 2,499,218 bytes (+14.5 KiB) on Linux x86-64.
- **Left.** About 1,470 bytes per person at the peak, above the input: [10 million do not fit yet](../design/large-reports.md).

### Without the trigrams of short texts

A text of at most 64 characters no longer keeps its trigrams, which took more memory than the text: they are read from it when it is filed or compared. How common each value is takes 4 bytes per record and field, not a table by value. Same machine and method as above, three alternated runs of each, against the build before. [Raw results](../../benchmarks/performance/report-trigrams-linux-x86_64.jsonl).

| Data | Time before | Time after | Peak before | Peak after |
| --- | --- | --- | --- | --- |
| Synthetic persons, by probability, 100,000 | 1.18 s | 1.11 s | 409 MiB | 386 MiB |
| Synthetic persons, by probability, 300,000 | 3.48 s | 3.36 s | 710 MiB | 666 MiB |
| Synthetic persons, by probability, 1,000,000 | 12.28 s | 11.89 s | 1,817 MiB | 1,707 MiB |
| Places, lexical, 300,000 | 0.592 s | 0.569 s | 285 MiB | 263 MiB |
| Synthetic names, edit, 100,000 | 0.121 s | 0.115 s | 116 MiB | 106 MiB |
| Synthetic names, edit, 1,000,000 | 1.70 s | 1.61 s | 817 MiB | 720 MiB |
| Synthetic names, lexical, 100,000 | 0.234 s | 0.233 s | 116 MiB | 109 MiB |
| Synthetic names, lexical, 1,000,000 | 10.50 s | 10.39 s | 857 MiB | 763 MiB |

- **Report alone.** Above the process that holds a table of 1,000,000 persons, 905 to 761 bytes per record after `add` and 1,482 to 1,362 at the peak of the native report, medians of three. The whole process gains less: its peak is now the matches as Python objects.
- **What pays for it.** Reading trigrams again would cost 9% on average over 17 shapes of names, 24% at a threshold of 0.6. A query now puts its trigrams and the positions of its letters once in a table for all its candidates, a join takes the sizes and signatures of stored texts from the index, and the random pairs that chance is learned from are first told by their bounds.
- **Losses.** Reports on 1,000 to 3,000 names take 0.3 to 0.5 ms longer. The index of 100,000 names builds in 83 ms instead of 69 on one thread, since it reads the trigrams that preparing a record used to compute; `add` to a lasting index is unchanged on one thread, and took 120 ms instead of 114 on 16 (medians of 7, two runs of each). Found later, against the same commit, medians of 5: exhaustive search on texts of 40 to 64 characters takes 1.4 times as long (218 ms instead of 151 for 60 searches of 3,000 records with two fields), and 6,000 texts of 56 to 64 characters at 0.6 take 1.25 s instead of 1.08.
- **Same results.** Equal pairs, scores and probabilities on every row above, on 17 shapes of names, on names in Latin, Cyrillic and Chinese characters, 5 shapes of long texts, historical_50k, febrl3 and febrl4.
- **Wheel.** 2,512,980 to 2,519,251 bytes (+6.1 KiB) on Linux x86-64.

### Matches read as a table

The matches of a report stay in Rust until they are read: as `Match` objects, made then in one step instead of two, or as the batches of an [Arrow stream](../reference/api.md#a-report-as-a-table). Same machine as above, three alternated runs of each, against the build before, another program using about one core. Times go from the records in memory to the matches read: every match as an object, or the table, whose two columns of IDs then become Python lists for persons. [Raw results](../../benchmarks/performance/report-table-linux-x86_64.jsonl), [script](../../benchmarks/performance/python_report_table.py) of the names with many matches.

| Data | Objects before | Objects after | Table |
| --- | --- | --- | --- |
| 100,000 names, 1,200,000 matches | 3.65 s, 1,901 MiB | 2.83 s, 1,213 MiB | 0.52 s, 537 MiB |
| Synthetic persons, by probability, 100,000 | 1.10 s, 379 MiB | 1.06 s, 369 MiB | 1.01 s, 365 MiB |
| Synthetic persons, by probability, 1,000,000 | 11.98 s, 1,684 MiB | 11.45 s, 1,698 MiB | 10.74 s, 1,690 MiB |
| Places, lexical, 300,000 | 0.610 s, 264 MiB | 0.589 s, 264 MiB | |
| Synthetic names, edit, 1,000,000 | 1.674 s, 719 MiB | 1.666 s, 720 MiB | |

- **Read batch by batch** and dropped, the 1,200,000 matches take 0.47 s and 439 MiB in all: the stream adds about 9 MiB to the peak of `find`.
- **No gain in memory with few matches.** At 1,000,000 persons and about 250,000 matches, the peak of the process is that of the search itself.
- **What stays.** A report keeps its matches in Rust beside the objects made from them.
- **Single searches** are unchanged: 0.41 ms on 2,000 names, matches read or not.
- **Same results.** Equal pairs and scores on every row of persons, names and places, and equal probabilities and weights on persons. A table holds the values of the objects, compared one by one in the tests.
- **Wheel.** 2,519,251 to 2,539,760 bytes (+20.0 KiB) on Linux x86-64.

### Bounds as tables

In a report on 1,000,000 persons, finding the values alike each other read 1.1 billion entries of the joins, at 12 to 20 ns of CPU each, and rejected nearly all of them after two divisions and branches that nothing predicts. The bounds of a join are now inverted once for its threshold: a candidate is rejected by comparing small integers ([method](../design/lexical-search.md#all-pairs)). Three smaller changes come with it: a join of few records lists them once instead of asking every record at each step, close values are searched for from one side when most values ask for them, and numbering the values and copying their texts use every thread. Same machine and method as above, three alternated runs of each, one for the second sample, against the build before, another program using about one core. [Raw results](../../benchmarks/performance/table-bounds-linux-x86_64.jsonl).

| Data | Time before | Time after | Peak before | Peak after |
| --- | --- | --- | --- | --- |
| Synthetic persons, by probability, 100,000 | 1.06 s | 0.95 s | 368 MiB | 377 MiB |
| Synthetic persons, by probability, 300,000 | 3.02 s | 2.56 s | 680 MiB | 688 MiB |
| Synthetic persons, by probability, 1,000,000 | 10.90 s | 8.85 s | 1,733 MiB | 1,696 MiB |
| Synthetic persons, second sample, 1,000,000 | 10.86 s | 8.80 s | 1,726 MiB | 1,647 MiB |
| Synthetic names, lexical, 100,000 | 0.229 s | 0.189 s | 106 MiB | 106 MiB |
| Synthetic names, lexical, 1,000,000 | 10.67 s | 6.97 s | 763 MiB | 763 MiB |
| Synthetic names, edit, 1,000,000 | 1.62 s | 1.49 s | 721 MiB | 720 MiB |
| Places, lexical, 100,000 | 0.139 s | 0.132 s | 133 MiB | 133 MiB |
| Places, lexical, 300,000 | 0.575 s | 0.510 s | 264 MiB | 264 MiB |
| Places, lexical, 1,000,000 | 3.94 s | 3.32 s | 828 MiB | 825 MiB |

- **Still behind Splink at 1,000,000 persons.** The same day, on the same first sample, it took 7.45 and 7.83 s at a minimum of 0.999, for an F1 of 0.944 against 0.982, with its default sample of 1e6 pairs; with 1e7, 18.8 s and 0.964 ([comparison](../benchmarks.md#larger-sizes-on-linux)).
- **Memory of persons.** The peak moves by about 20 MiB from run to run. Over nine runs of each, two at a time, on nearly the final build, the medians were 366 and 371 MiB at 100,000, 678 and 679 at 300,000.
- **Tried and not kept.** The joins of the samples side by side: as fast, for 10 to 13 MiB more.
- **Losses.** 30,000 names at 0.9 and at 1.0 take 0.7 ms longer, 3%, seen on the build before the last edit.
- **Same results.** Equal pairs and scores on every row above, on 17 shapes of names, 7 of long texts, historical_50k, febrl3 and febrl4, with equal probabilities and weights where there are some.
- **Wheel.** 2,654,454 to 2,667,632 bytes (+12.9 KiB) on Linux x86-64, both built in one directory.

### Two parts in one key

A report on 1,000,000 names read 10,900 entries of the join for each name, 7,800 under segments and 3,000 under trigrams, and nearly all of its 7 s went there. Longer lists come with more records, so this work is quadratic. A key now holds two segments, or two trigrams, where a sample says it pays ([method](../design/lexical-search.md#all-pairs)): 2,300 entries for each name. Alone, this gained nothing: the 390 lookups added for each name waited for memory as long as the entries spared. Asked for together, they do not.

Same machine and method as above, three alternated runs of each, four for persons at 1,000,000, two at 0.6 and for the second sample, against the build before, another program using about one core. [Raw results](../../benchmarks/performance/keys-of-two-linux-x86_64.jsonl).

| Data | Minimum | Time before | Time after | Peak before | Peak after |
| --- | --- | --- | --- | --- | --- |
| Synthetic names, lexical, 100,000 | 0.8 | 0.189 s | 0.190 s | 107 MiB | 108 MiB |
| Synthetic names, lexical, 300,000 | 0.8 | 0.867 s | 0.830 s | 263 MiB | 257 MiB |
| Synthetic names, lexical, 1,000,000 | 0.8 | 7.10 s | 4.21 s | 764 MiB | 706 MiB |
| Synthetic names, lexical, 2,000,000 (one run) | 0.8 | 31.0 s | 11.2 s | 1,479 MiB | 1,340 MiB |
| Synthetic names, lexical, 300,000 | 0.75 | 3.74 s | 2.10 s | 276 MiB | 277 MiB |
| Synthetic names, lexical, 200,000 | 0.7 | 5.39 s | 3.36 s | 212 MiB | 196 MiB |
| Synthetic names, lexical, 100,000 | 0.6 | 11.3 s | 11.3 s | 276 MiB | 277 MiB |
| Places, lexical, 100,000 | 0.8 | 0.132 s | 0.130 s | 133 MiB | 133 MiB |
| Places, lexical, 300,000 | 0.8 | 0.507 s | 0.491 s | 264 MiB | 266 MiB |
| Places, lexical, 1,000,000 | 0.8 | 3.31 s | 3.06 s | 827 MiB | 772 MiB |
| Places, lexical, 300,000 | 0.7 | 1.98 s | 1.84 s | 316 MiB | 292 MiB |
| Synthetic names, edit, 1,000,000 | 0.85 | 1.50 s | 1.48 s | 721 MiB | 699 MiB |
| Places, edit, 1,000,000 | 0.85 | 1.79 s | 1.79 s | 760 MiB | 763 MiB |
| Synthetic persons, by probability, 100,000 | | 0.88 s | 0.88 s | 375 MiB | 366 MiB |
| Synthetic persons, by probability, 300,000 | | 2.39 s | 2.28 s | 679 MiB | 652 MiB |
| Synthetic persons, by probability, 1,000,000 | | 8.60 s | 7.89 s | 1,710 MiB | 1,688 MiB |
| Synthetic persons, second sample, 1,000,000 | | 8.55 s | 7.91 s | 1,713 MiB | 1,697 MiB |

- **Growth.** Twice as many names, from one to two million, take 2.7 times longer instead of 4.4. It is still more than linear.
- **Persons.** Most of the gain is in their postcodes: a join that few values search files only what they look up, and choosing the keys of a join uses every thread.
- **Still behind Splink at 1,000,000 persons**, by about 4%: 7.96 and 7.57 s on the first sample, 7.62 and 7.55 s on the second, measured after these runs and not in the file of this section, with its default sample of 1e6 pairs and its lower F1 ([comparison](../benchmarks.md#larger-sizes-on-linux)).
- **Tried and not kept.** Such keys at every minimum: 3 to 12% slower at 0.6, mixed at 0.65. Candidates kept unverified from one part to the next: 2.1 GiB for 100,000 names at 0.6. Parts of keys by hash: every key is made again for each, 8 parts are slower than none.
- **Limits of the measurement.** This CPU has 96 MiB of L3 cache, more than most; the gain elsewhere is not measured, nor is the effect of the hint on ARM, where there is none.
- **Losses.** 30,000 names at 0.9 take 1 ms longer, 4%.
- **Same results.** Equal pairs and scores on every row above, on 17 shapes of names, historical_50k, febrl3 and febrl4, with equal probabilities and weights where there are some.
- **Wheel.** 2,712,643 to 2,741,359 bytes (+28.0 KiB) on Linux x86-64, both built in one directory. Compiling the parallel helpers once for each type instead of each closure gave 18 KiB back.

### Ten million names

Keys of two parts left two costs in a report on names: the lookups, 595 for each of two million names, and a far read for the summary of each entry. Each pair is now found from one of its texts, which halves the lookups, and the lists hold the bound that rejects most of what they contain ([method](../design/lexical-search.md#all-pairs)).

Same machine as above, another program using about one core. Names read from an Arrow table; the peak is that of the process, the table and Python included. Medians of three alternated runs up to 2,000,000, one run above, against the build before. [Raw results](../../benchmarks/performance/one-way-linux-x86_64.jsonl).

| Data | Minimum | Time before | Time after | Peak before | Peak after |
| --- | --- | --- | --- | --- | --- |
| Synthetic names, lexical, 100,000 | 0.8 | 0.16 s | 0.11 s | 301 MiB | 300 MiB |
| Synthetic names, lexical, 300,000 | 0.8 | 0.74 s | 0.40 s | 391 MiB | 391 MiB |
| Synthetic names, lexical, 1,000,000 | 0.8 | 4.00 s | 2.01 s | 630 MiB | 631 MiB |
| Synthetic names, lexical, 2,000,000 | 0.8 | 10.3 s | 5.33 s | 1,038 MiB | 1,037 MiB |
| Synthetic names, lexical, 5,000,000 | 0.8 | 48.7 s | 20.0 s | 2,278 MiB | 2,276 MiB |
| Synthetic names, lexical, 10,000,000 | 0.8 | 144.7 s | 57.9 s | 4,296 MiB | 4,278 MiB |
| Synthetic names, lexical, 300,000 | 0.7 | 6.02 s | 4.15 s | 404 MiB | 403 MiB |
| Places, lexical, 300,000 | 0.8 | 0.41 s | 0.34 s | 378 MiB | 377 MiB |
| Places, lexical, 1,000,000 | 0.8 | 2.30 s | 1.75 s | 699 MiB | 709 MiB |
| Synthetic names, edit, 1,000,000 | 0.85 | 0.96 s | 0.78 s | 628 MiB | 644 MiB |
| Synthetic names, edit, 2,000,000 | 0.85 | 2.42 s | 1.84 s | 1,066 MiB | 1,036 MiB |
| Synthetic names, edit, 5,000,000 | 0.85 | 8.78 s | 5.52 s | 2,262 MiB | 2,305 MiB |
| Synthetic names, edit, 10,000,000 | 0.85 | 23.6 s | 16.2 s | 4,272 MiB | 4,283 MiB |
| Places, edit, 1,000,000 | 0.85 | 1.01 s | 0.89 s | 704 MiB | 678 MiB |
| Places, edit, 9,203,844 | 0.85 | 41.9 s | 29.3 s | 7,912 MiB | 7,906 MiB |

The places are every distinct name of more than three characters of GeoNames, 8,282,885, with one record in ten that copies another with one or two edits. The synthetic names have one copy in ten too, one character apart.

- **Quality at 10,000,000 synthetic names.** Recall and precision on the pairs of copies are 0.672 and 0.794 in lexical mode, 0.979 and 0.629 in edit mode. More records bring more names that are alike by chance: precision falls with the size at a fixed minimum.
- **Places are not deduplicated by their name alone.** 19.9 million pairs reach 0.85, 5% of them copies: two villages may differ by a letter. They also set the peak, a match taking several hundred bytes.
- **Growth.** Twice as many names, from five to ten million, take 2.9 times longer in lexical mode as in edit mode. It is still more than linear.
- **Where the time goes**, for 5,000,000 names in lexical mode: of the CPU time of the searches, a third counts bits in the lists, a fifth makes the keys, a fifth compares texts.
- **Tried and not kept.** Asking ahead for the texts to compare: 2% of the time. Tables of 4 and 2.5 million entries, which the cache holds: 10 to 15% slower, each part being searched by every record. Tables of 16 entries per record: as fast, 90 MiB more for a million names.
- **AVX2** takes about 5% of the time off for 5,000,000 names; without it, the bound is counted one entry at a time.
- **Repeated names.** 100,000 records of 2,000 names, 2.9 million pairs of which 1,000 are kept: 0.62 to 0.47 s, for 13 MiB more (runs not kept).
- **Losses.** Edit mode takes 16 MiB more for a million names. 30,000 names take up to 2 ms longer, in one run of each, too few to tell it from noise. Links, reports by probability and records left to the index gain nothing.
- **Same results.** Equal pairs on every row, and for persons by probability at 300,000 and 1,000,000.
- **Wheel.** 2,741,356 to 2,752,675 bytes (+11.1 KiB) on Linux x86-64, both built in one directory.

### Many suggestions

`suggest` sorted its questions one insertion at a time, so its time grew with the square of `limit`. It now sorts them once in `limit` additions. 20,000 records of four fields, 4 threads, one call each, on a machine busy with other work: limits of 1,000, 10,000 and 100,000 took 1.08, 2.42 and 18.3 s, and take 0.95, 1.03 and 1.37 s. The suggestions are the same, in the same order. A limit of 10 is unchanged.

## Joins on common values and templates

Two regressions of the joins above, found in review and fixed after them. Ryzen 7 5800X3D, release builds, warm. Common values: one run each on 8 threads, other programs working. Templates: medians of three runs on 16 threads, one at 0.9. "Before" is the build before keys of two parts, "with" the one that had them.

| Data, lexical | Minimum | Before | With | Now | Peak: before, with, now |
| --- | --- | --- | --- | --- | --- |
| 70,000 names, 8,000 the same, `find` | 0.85 | 4.42 s | 7.54 s | 5.57 s | 79, 431, 100 MiB |
| 70,000 names, 16,000 the same, `group` | 0.85 | 0.21 s | 10.64 s | 0.25 s | 80, 1,219, 109 MiB |
| 100,000 names, each in one of 100 cities, `find` | 0.85 | 6.22 s | 9.60 s | 8.53 s | 99, 574, 108 MiB |
| "invoice number 0012345 payment received", 70,000 | 0.95 | 0.100 s | 0.998 s | 0.095 s | |
| The same, 66,000 | 0.9 | 22.1 s | 32.1 s | 23.3 s | |
| "order 00123456 shipped to warehouse", 80,000 | 0.95 | 1.773 s | 0.086 s | 0.087 s | |
| Synthetic names, 100,000 | 0.8 | 0.166 s | 0.121 s | 0.120 s | |

- **Common values.** The searches done ahead kept every pair found, and the pairs of a value grow with its square. They are now given up beyond 8 pairs per record.
- **Templates.** Keys of two parts were chosen by what single parts read, not by what two would still read.
- **Unchanged.** One million synthetic names in lexical and edit mode, and 300,000 persons by probability: within noise over three alternated runs, with equal pairs, and for persons an equal F1. Every row above has equal pairs.
- **Left.** The first common values cost up to a third more than before these joins, since the first attempt is lost. Templates at 0.9 still take 22 s: most of these texts are nearly alike.

## Joins within long lists, only when they pay

With emails compared by equality, `find` by probability on 1,000,000 persons spent 0.7 s building joins of names, cities and postcodes within the long lists of a first name or a city, and five of these eight joins were then searched 500 times or fewer. Each is now built only if a sample of the records says that it spares more than it costs ([design](../design/search.md#pairs-by-value)). What a record reads of each field is also gathered once by plan, not once by record and class.

Ryzen 7 5800X3D, release builds, warm, 16 threads, nothing else running. Synthetic persons of [large_persons.py](../../benchmarks/comparison/large_persons.py), medians of three runs, the two builds alternated ([raw results](../../benchmarks/performance/joins-within-lists-linux-x86_64.jsonl)).

| Persons | Fields | Minimum | Before | After | Peak, before | Peak, after |
| --- | --- | --- | --- | --- | --- | --- |
| 100,000 | emails exact | 0.2 | 0.71 s | **0.68 s** | 357 MiB | 352 MiB |
| 300,000 | emails exact | 0.2 | 1.91 s | **1.83 s** | 631 MiB | 634 MiB |
| 1,000,000 | emails exact | 0.2 | 6.49 s | **6.01 s** | 1,724 MiB | 1,573 MiB |
| 1,000,000, linked | emails exact | 0.2 | 5.36 s | **4.89 s** | 1,800 MiB | 1,695 MiB |
| 1,000,000 | all texts | 0.99 | 7.86 s | **7.72 s** | 1,672 MiB | 1,642 MiB |

- **Same reports.** Every pair, score and probability is equal on 96 reports of 10,000 to 100,000 persons: four schemas, four minimums, `find` and `link`. So are those of `historical_50k` and `febrl4` at 0.5 and 0.99. At 300,000 and 1,000,000, only F1 was compared.
- **More pairs are bounded** where a join is left out, since a few records then read their lists whole: that is cheaper than the join.
- **One at a time.** Two joins may each make up for the other. Judged apart, both looked useless and both were left out: the least useful one now leaves first, and the others are judged again.
- **Wheel.** 2,688,318 to 2,693,494 bytes (+5.1 KiB) on Linux x86-64, both built in one directory.

## Records in columns

The records of a temporary index, those of `find`, `group` and `link` without a semantic field, are kept in columns: a number of 4 bytes for each field of a record, 32 bytes for each distinct prepared value and one buffer for the texts of a field ([step 1](../design/large-reports.md#steps)). Before, each record held a pointer to each of its fields, and each field its own text. A lasting index keeps its records one by one, as before.

Ryzen 7 5800X3D, release builds, warm, 16 threads, another program using about one core. Medians of three runs, the two builds alternated, against the build before ([raw results](../../benchmarks/performance/records-in-columns-linux-x86_64.jsonl)). The peak is that of the process for persons, and what the report adds to it for names.

| Data | Before | After | Peak, before | Peak, after |
| --- | --- | --- | --- | --- |
| Persons, emails exact, at 0.3, 1,000,000 | 6.14 s | **5.65 s** | 1,574 MiB | **1,227 MiB** |
| Persons, all texts, at 0.99, 1,000,000 | 7.49 s | **7.32 s** | 1,647 MiB | **1,329 MiB** |
| Persons, all texts, at 0.99, 100,000 | 838 ms | 842 ms | | |
| Persons, all texts, at 0.99, 10,000 | 263 ms | 264 ms | | |
| Synthetic names, edit, 1,000,000 | 1.34 s | **1.10 s** | 311 MiB | **119 MiB** |
| Synthetic names, lexical, 1,000,000 | 1.90 s | **1.70 s** | 336 MiB | **141 MiB** |
| Synthetic names, edit, 100,000 | 94 ms | **83 ms** | | |
| Synthetic names, lexical, 100,000 | 128 ms | **120 ms** | | |
| Synthetic names, edit, 1,000 | 2.07 ms | **1.88 ms** | | |

- **Report alone.** Above the process that holds a table of 1,000,000 persons, 764 to 425 bytes per record after `add` and 1,265 to 978 at the peak, medians of three. At 2,000,000, one run: 1,209 to 954.
- **What pays for it.** Each thread puts the records it prepares in columns of its own while it has them at hand, and frees them; the parts are then joined, one field per thread. Bounds read the text of a value from a table by value where records share it.
- **Losses.** Records added one by one to a lasting index take 1 to 5% longer, 0.1 to 0.2 µs each, and searches one by one 0 to 2%: a record may now be kept in two ways, and each read asks which.
- **Wide tables, found by a later review.** 3,000 records of 30 fields, 20 of them `Exact`, by probability: 346 to 464 ms at first (5 threads, best of 8 alternated runs), since chance pairs read the text of values that their lengths tell apart. Lengths are now read first: 394 ms, still 14% slower than one by one. By score, 40 to 44 ms.
- **Found on the way.** The first version was as fast at 1,000,000 persons and 5 to 10% slower from 1,000 to 100,000: the random pairs that chance is learned from read all the fields of both records before the bounds told most of them apart.
- **Same reports.** Equal pairs, scores and probabilities on 64 reports of 3,000 and 30,000 persons, on typed values, objects, partitions, links, groups and searches, on 17 shapes of names, 8 of long texts, historical_50k, febrl3 and febrl4. At 1,000,000, the number of matches and F1 were compared.
- **Wheel.** 2,774,060 to 2,835,214 bytes (+59.7 KiB) on Linux x86-64, both built with an older compiler than CI's by mistake, which makes about 80 KB more; 6.30 MiB installed.
