"""Tables of results.md from what the `weights_stability` example measured.

Each argument is the file one run of the example wrote for one dataset::

    python benchmarks/spikes/weights-stability/tables.py \\
        /tmp/weights-historical_50k.json /tmp/weights-febrl3.json \\
        --output benchmarks/spikes/weights-stability/results.json

The runs are written to `--output`, numbers rounded to six decimals, and
the tables to standard output. A row of a table is the mean over the samples
of one share, with the lowest and the highest where they are given.
"""

import argparse
import json
import pathlib
import statistics
from typing import Any

DECISIONS = ("0.5", "0.9", "0.99")
CLASSES = ("0.05 to 0.5", "0.5 to 0.9", "0.9 to 0.99", "0.99 to 0.999", "0.999 and more")
PROTOCOLS = {"records": "of the records", "entities": "of the entities"}

Run = dict[str, Any]


def rounded(value: Any) -> Any:
    if isinstance(value, float):
        return round(value, 6)
    if isinstance(value, dict):
        return {key: rounded(item) for key, item in value.items()}
    if isinstance(value, list):
        return [rounded(item) for item in value]
    return value


def at(run: Run, *path: str | int) -> float:
    node: Any = run
    for key in path:
        node = node[key]
    return float(node)


def mean(runs: list[Run], *path: str | int) -> float:
    return statistics.fmean(at(run, *path) for run in runs)


def spread(runs: list[Run], *path: str | int) -> str:
    values = [at(run, *path) for run in runs]
    return f"{min(values):.3f} to {max(values):.3f}"


def samples(dataset: Run) -> list[tuple[str, list[Run]]]:
    """The runs of each protocol and share, under the name of their row."""
    rows = []
    for protocol, name in PROTOCOLS.items():
        shares = sorted({run["share"] for run in dataset["runs"] if run["protocol"] == protocol})
        for share in shares:
            runs = [
                run
                for run in dataset["runs"]
                if run["protocol"] == protocol and run["share"] == share
            ]
            rows.append((f"{share:.0%} {name}", runs))
    return rows


def table(header: list[str], rows: list[list[str]]) -> None:
    print("| " + " | ".join(header) + " |")
    print("|" + " --- |" * len(header))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def decisions(dataset: Run) -> None:
    """Pairs against labels at each minimum probability, weights kept."""

    def cells(runs: list[Run], part: str) -> list[str]:
        out = []
        for minimum in DECISIONS:
            where = (part, "decisions", minimum)
            precision, recall = mean(runs, *where, "precision"), mean(runs, *where, "recall")
            out.append(f"{precision:.1%} / {recall:.1%} / {mean(runs, *where, 'f1'):.3f}")
        return [*out, f"{mean(runs, part, 'best_f1', 'f1'):.3f}"]

    rows = [["all the records", *cells([{"kept": dataset["all"]["measured"]}], "kept")]]
    rows += [[name, *cells(runs, "kept")] for name, runs in samples(dataset)]
    header = ["Weights learned from", *(f"At {minimum}" for minimum in DECISIONS), "Best F1"]
    table(header, rows)


def distances(dataset: Run) -> None:
    """How far the weights of a sample are from those of all the records."""
    rows = []
    for name, runs in samples(dataset):
        rows.append(
            [
                name,
                f"{mean(runs, 'sample_records'):,.0f}",
                f"{mean(runs, 'distance', 'prior'):+.2f}",
                f"{mean(runs, 'distance', 'm', 'mean'):.2f}",
                f"{mean(runs, 'distance', 'u', 'mean'):.2f}",
                f"{mean(runs, 'distance', 'bits', 'mean'):.2f}",
                f"{mean(runs, 'kept', 'bits_moved', 'median_absolute'):.2f}",
                f"{mean(runs, 'kept', 'bits_moved', 'p95_absolute'):.2f}",
                spread(runs, "kept", "decisions", "0.9", "f1"),
            ]
        )
    header = [
        "Sample",
        "Records",
        "Prior",
        "m",
        "u",
        "Bits of a level",
        "Pair, median",
        "Pair, 95%",
        "F1 at 0.9",
    ]
    table(header, rows)


def parts(dataset: Run) -> None:
    """What is kept from the sample: the weights, the counts, or both."""
    rows = []
    for name, runs in samples(dataset):
        frozen = [run for run in runs if "counts" in run]
        if not frozen:
            continue
        row = [name]
        for part in ("kept", "counts", "both"):
            where = (part, "decisions", "0.9")
            row.append(
                f"{mean(frozen, *where, 'precision'):.1%} / {mean(frozen, *where, 'recall'):.1%}"
                f" / {mean(frozen, *where, 'f1'):.3f}, {mean(frozen, part, 'best_f1', 'f1'):.3f},"
                f" {mean(frozen, part, 'bits_moved', 'p95_absolute'):.2f}"
            )
        rows.append(row)
    table(["Sample", "Weights kept", "Counts kept", "Both kept"], rows)


def probabilities(dataset: Run) -> None:
    """Probabilities against labels, weights kept."""
    columns = [("all the records", [{"kept": dataset["all"]["measured"]}]), *samples(dataset)]
    rows = []
    for position, name in enumerate(CLASSES):
        row = [name]
        for _, runs in columns:
            where = ("kept", "probabilities", position)
            row.append(
                f"{mean(runs, *where, 'pairs'):,.0f}: {mean(runs, *where, 'mean_given'):.3f}"
                f" / {mean(runs, *where, 'true'):.3f}"
            )
        rows.append(row)
    table(["Probability given", *(name for name, _ in columns)], rows)


def learned(dataset: Run) -> None:
    """The weights of all the records, in bits."""
    weights = dataset["all"]["weights"]
    rows = [
        [f"`{path}`", *(f"{bits:+.1f}" for bits in field["bits"])]
        for path, field in weights["fields"].items()
    ]
    table(["Field", "Equal", "Close", "Partial", "Different"], rows)
    seconds = dataset["indicative_seconds"]
    print(
        f"Prior {weights['prior']:+.2f} bits, from {weights['rows']:,} candidate pairs."
        f" Indicative: fit {seconds['fit']:.1f} s, report {seconds['report']:.1f} s,"
        f" {dataset['threads']} threads.\n"
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("measured", nargs="+", type=pathlib.Path)
    parser.add_argument("--output", type=pathlib.Path)
    arguments = parser.parse_args()
    datasets = [json.loads(path.read_text()) for path in arguments.measured]
    if arguments.output is not None:
        arguments.output.write_text(json.dumps(rounded(datasets), indent=1) + "\n")
    for dataset in datasets:
        print(
            f"## `{dataset['dataset']}`: {dataset['records']:,} records,"
            f" {dataset['true_pairs']:,} true pairs\n"
        )
        for section in (decisions, distances, parts, probabilities, learned):
            print(f"**{(section.__doc__ or '').strip()}**\n")
            section(dataset)


if __name__ == "__main__":
    main()
