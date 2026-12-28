# Suggested schema

*New after 1.0.2.*

`suggest_schema` reads a table once and proposes which columns to compare, and how. It is a starting point to read and edit, never applied by itself: a Finder still takes the schema you give it.

```python
from univo import Finder, suggest_schema

people = [
    {"id": 1, "name": "Ada Lovelace", "email": "ada@example.org", "born": 1815, "note": None},
    {"id": 2, "name": "Ada Lovelase", "email": "ada@example.org", "born": 1815, "note": None},
    {"id": 3, "name": "Alan Turing", "email": "alan@example.org", "born": 1912, "note": None},
]
suggestion = suggest_schema(people)
print(suggestion)
finder = Finder(schema=suggestion.schema)
```

```text
Schema(
    id_field="id",
    fields={
        "name": Text(),  # texts
        "email": Exact(),  # emails, equal in the same case only
        "born": Exact(),  # numbers, equal or not
    },
)
# Left out:
# "note": no value
```

## What is read

One pass over the records, in Rust, without a model or a network access. For each column, nested ones included: the types of its values, how many are missing, and how many differ. Different values are counted by fingerprint, and the count stops at 65,536 once a repeat can no longer change the suggestion. Memory grows with the table only for columns that never repeat a value and are named as identifiers or hold no text. The texts of the first 1,000 records are kept until the end, to find columns that repeat others.

## The rules

In this order, for each column:

| What the column holds | Suggested |
| --- | --- |
| A type Univo does not read, such as a date, or objects in some records and a value or null in others | Left out, with the reason |
| No value, or a single one | Left out: it tells no two records apart |
| A text or an integer in every record, never twice, in a column named as an identifier (`id`, `customer_id`, `customerId`, `uuid`, `guid`, `key`) | `id_field` for the first such column, `id` before any other. The next ones are left out |
| Numbers, booleans or lists, never twice in 50 values or more | Left out: no two records can agree |
| Numbers, booleans, lists, or several types | `Exact()` |
| Emails, in 9 texts of 10 | `Exact()` |
| At most 20 different texts, each 50 times or more on average | `Exact()`: a category |
| The words of two other text columns, or more, and little else | Left out: the same evidence would count twice |
| Other texts | `Text()` |

A column repeats another when it holds all its words in 8 records of 10, among the first 1,000 that have both. It is left out when it repeats at least two columns and they cover 80% of its words: a full name beside a first name and a surname, but not an address that holds the city, since the street is in no other column.

`conflict="reject"`, `partition_by`, `required` and semantic fields are never suggested: they state what a value means, which the values do not tell.

## Why these rules

They were chosen on the validation halves of the [record datasets](../benchmarks.md#record-datasets) and on synthetic persons, by the F1 of `group(min_probability=0.9)`:

- **Emails as texts** are alike whenever two names are. With `Exact()`, 100,000 synthetic persons go from .983 to .998. On a table made to mislead, 20,000 persons sharing 60 first names and 80 surnames, precision at 0.99 goes from .004 to .46: still too low to merge anything.
- **Other codes stay texts.** With `Exact()` for every value of digits, a birth date with one typo says "different": historical_50k falls from .936 to .868.
- **A full name beside its parts** counts one piece of evidence twice, and takes twice the time: .931 with it, .936 without.

On the test halves, with nothing else set, it finds entities better than the automatic modes of GoldenMatch on the six tables measured ([results](../../benchmarks/records/README.md#results)). Reading 1,000,000 persons of seven columns takes 0.8 s and 40 MiB on a Ryzen 7 5800X3D.

## Limits

- It knows shapes, not meanings. Two columns that say the same thing are both kept, copies included, and a phone is a text.
- An identifier that a record repeats, or misses, is compared as any other column: it may be a person's number, the best evidence there is, or a row number of a table exported twice, which says that copies differ. The values do not tell which, so the reason asks.
- Emails are compared as they are: `Ada@x.org` and `ada@x.org` are two.
- A single compared field cannot be weighed: decide by `min_score` then, as the [guide](../guide.md#decide-by-probability) says.
- A table of more than 1,024 columns is refused. At most 64 are compared, the first ones, and among the first 64 text columns only are those that repeat others looked for.
