# Univo

**Find duplicates in any Python dataset.**

Match records by spelling, meaning and structure, from a list of strings to millions of rows.
Built in Rust. Runs locally. Zero Python dependencies.

[![PyPI](https://img.shields.io/pypi/v/univo)](https://pypi.org/project/univo/)
[![Python 3.11+](https://img.shields.io/badge/python-3.11%2B-blue)](https://pypi.org/project/univo/)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](https://github.com/leopoldch/univo/blob/main/LICENSE)

[Documentation](https://leopoldch.github.io/univo/) · [Quickstart](https://leopoldch.github.io/univo/guide/) · [API Reference](https://leopoldch.github.io/univo/reference/api/) · [Benchmarks](https://leopoldch.github.io/univo/benchmarks/)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://leopoldch.github.io/univo/assets/decisions-dark.svg">
  <img alt="Northwnd Traders, with the same city and VAT number as Northwind Traders, is a likely duplicate. A Northwind Traders with another VAT number is ruled out." src="https://leopoldch.github.io/univo/assets/decisions-light.svg" width="720">
</picture>

## Quickstart

```bash
pip install univo
```

```python
from univo import Finder

names = ["Amazon", "Amiazon", "Google"]
for match in Finder().find(names).matches:
    print(names[match.left_id], "~", names[match.right_id], round(match.score, 2))
```

```text
Amazon ~ Amiazon 0.86
```

From a DataFrame, Univo can propose what to compare and learn how much each column counts:

```python
import pandas as pd
from univo import Finder, suggest_schema

df = pd.read_csv("customers.csv")
finder = Finder(schema=suggest_schema(df).schema)
groups = finder.group(df, min_probability=0.9)
```

pandas, Polars, PyArrow and DuckDB tables are read directly.

## Why Univo

- **Rules come first.** A conflicting VAT number or another tenant rules a match out, whatever the score.
- **Matches are explained.** Each has a score per field and the reasons behind it.
- **No labels needed.** Probabilities are learned from your own records.
- **Search is exact by default.** If a limit cuts a result short, the report says so.
- **One small wheel.** Under 3 MiB, with no server and no API key.

## Performance

| Records | Compared by | Time |
| --- | --- | --- |
| 100,000 names | Meaning | 0.52 s |
| 1,000,000 names | Edit distance | 1.6 s |
| 10,000,000 names | Edit distance | 11.7 s |

Synthetic company names, AMD Ryzen 7 5800X3D, 16 threads, Univo 1.1.0. [Method and comparisons](https://leopoldch.github.io/univo/benchmarks/#larger-sizes-on-linux).

## Structured records

```python
from univo import Exact, Finder, Schema, Text

schema = Schema(
    id_field="id",
    fields={"company": Text(), "city": Text(), "vat": Exact(conflict="reject")},
)
customers = [
    {"id": 1, "company": "Northwind Traders", "city": "Lyon", "vat": "FR401"},
    {"id": 2, "company": "Northwnd Traders", "city": "LYON", "vat": "FR401"},
    {"id": 3, "company": "Northwind Traders", "city": "Lyon", "vat": "FR999"},
    {"id": 4, "company": "Contoso", "city": "Paris", "vat": "FR872"},
]
for match in Finder(schema=schema).find(customers).matches:
    print(match.left_id, match.right_id, round(match.score, 2), match.reasons)
```

```text
1 2 0.98 ['company: edit_distance', 'city: edit_distance', 'vat: exact']
```

## Semantic matching

```python
finder = Finder(schema=Schema(fields={"activity": Text(mode="semantic")}))
shops = ["online clothing store", "shop selling clothes on the internet", "steel factory"]
for match in finder.find([{"activity": shop} for shop in shops], min_score=0.6).matches:
    print(shops[match.left_id], "~", shops[match.right_id], round(match.score, 2))
```

```text
online clothing store ~ shop selling clothes on the internet 0.79
```

The multilingual model weighs 15 MB. It is downloaded once, then works offline.

## Real-time detection

```python
finder = Finder(schema=schema)
finder.add(customers[:1])

for customer in customers[1:]:
    print(customer["company"], "->", finder.check_or_add(customer).status)
```

```text
Northwnd Traders -> review
Northwind Traders -> inserted
Contoso -> inserted
```

`review` means that a similar record exists: nothing is inserted, and your application decides.

## License

MIT
