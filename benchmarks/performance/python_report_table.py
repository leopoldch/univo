"""Measure reading many matches: as objects, or through the Arrow stream of the report.

    python_report_table.py matches|stream|table

100,000 names in groups of 25 equal ones: 1,200,000 matches. Needs PyArrow
and a release wheel. `stream` drops each batch once it is read, `table` keeps
them all. Run each in its own process: peak memory is that of the process.
"""

import json
import resource
import sys
import time

import pyarrow as pa
from univo import Finder, Schema, Text


def main() -> None:
    how = sys.argv[1]
    names = [f"company {group * 7919 % 1_000_003} trading" for group in range(4000)]
    records = [{"id": i, "name": names[i // 25]} for i in range(100_000)]
    finder = Finder(schema=Schema(id_field="id", fields={"name": Text(mode="edit")}))
    start = time.perf_counter()
    report = finder.find(records, min_score=0.97, limit=2**32 - 1)
    found = time.perf_counter()
    if how == "matches":
        count = len(report.matches)
    elif how == "stream":
        count = sum(batch.num_rows for batch in pa.RecordBatchReader.from_stream(report))
    else:
        count = pa.table(report).num_rows
    line = {
        "read_as": how,
        "matches": count,
        "find_seconds": round(found - start, 2),
        "read_seconds": round(time.perf_counter() - found, 2),
        "peak_rss_mib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024,
    }
    print(json.dumps(line))


if __name__ == "__main__":
    main()
