"""One record proposed for each group: which value of each field is kept.

Only values are chosen here. Which records are one entity is decided by
``Finder.group``, or by the caller.
"""

from __future__ import annotations

from collections.abc import Callable, Hashable, Iterable, Mapping, Sequence
from copy import deepcopy
from datetime import date
from numbers import Number
from typing import Any, NamedTuple

from univo import _univo
from univo._api import Group, MergedRecord, MergeRule, RecordId

NAMES = ("most_common", "first", "longest", "min", "max", "newest")
GROUPS = "what `group` returned, or groups of record IDs, not the pairs of `find`"
UNCHANGING = (str, int, float, date, type(None))
RULES = ", ".join(f'"{name}"' for name in NAMES)


class Value(NamedTuple):
    """A value that some records hold, and the places of these records."""

    value: Any
    places: list[int]


def is_missing(value: object) -> bool:
    """As when records are compared, and what a DataFrame gives for no value."""
    if isinstance(value, str):
        return not value.strip()
    if value is None or type(value).__name__ in ("NaTType", "NAType"):
        return True
    return isinstance(value, Number) and value != value


def equal(left: Any, right: Any) -> bool:
    """Same types and values, at any depth: ``==`` on arrays broadcasts their items."""
    if type(left) is not type(right):
        return False
    if left is right:
        return True
    if isinstance(left, (str, int, float)):
        return bool(left == right)
    if isinstance(left, Mapping):
        same_keys = equal(set(left), set(right))
        return same_keys and all(equal(left[key], right[key]) for key in left)
    if isinstance(left, (set, frozenset)):
        others = {item: item for item in right}
        return bool(left == right) and all(equal(item, others[item]) for item in left)
    shape = getattr(left, "shape", None)
    if shape or isinstance(left, (list, tuple)):
        if shape != getattr(right, "shape", None) or len(left) != len(right):
            return False
        return all(map(equal, left, right))
    return bool(left == right)


def snapshot(record: Mapping[str, Any]) -> dict[str, Any]:
    """The record as it is now: an iterator may fill the same objects again."""
    return {
        name: value if isinstance(value, UNCHANGING) else deepcopy(value)
        for name, value in record.items()
    }


def distinct(values: list[tuple[int, Any]]) -> list[Value]:
    """The values in order, each once. 1, 1.0 and True are three values."""
    if all(equal(value, values[0][1]) for _, value in values):
        return [Value(values[0][1], [place for place, _ in values])] if values else []
    found: list[Value] = []
    alike: dict[object, list[Value]] = {}
    for place, value in values:
        try:
            near = alike.setdefault((type(value), value), [])
        except TypeError:  # A list or a dict.
            near = alike.setdefault(type(value), [])
        known = next((known for known in near if equal(known.value, value)), None)
        if known is None:
            known = Value(value, [])
            near.append(known)
            found.append(known)
        known.places.append(place)
    return found


def most_common(values: list[Value]) -> Value:
    """On a tie between texts, the one closest to all the values."""
    counts = [len(value.places) for value in values]
    most = max(counts)
    if counts.count(most) > 1 and len(counts) > 2:
        texts = [value.value for value in values]
        if all(isinstance(text, str) for text in texts):
            try:
                return values[_univo.central_text(texts, counts)]
            except UnicodeEncodeError:  # Half of a surrogate pair.
                pass
    return values[counts.index(most)]


def extreme(values: list[Value], rule: str, field: str, by: Callable[[Value], Any]) -> Value:
    """The first of the values that ``by`` puts first or last."""
    try:
        return min(values, key=by) if rule == "min" else max(values, key=by)
    except (TypeError, ValueError):
        raise _univo.invalid_option(
            "rules", f'values that can be ordered for the rule "{rule}" of {field!r}'
        ) from None


def check_rule(name: str, rule: object, newest_by: str | None) -> None:
    if not callable(rule) and rule not in NAMES:
        raise _univo.invalid_option(name, f"one of {RULES}, or a function of the values")
    if rule == "newest" and newest_by is None:
        raise _univo.invalid_option("newest_by", 'the field to date records by, for "newest"')


def identifier(record: Mapping[str, Any], path: list[str]) -> Any:
    value: Any = record
    for key in path:
        value = value.get(key) if isinstance(value, Mapping) else None
    return value


def merge(
    records: Iterable[Mapping[str, Any]],
    groups: Iterable[Group | Sequence[RecordId]],
    id_field: str | None,
    default: MergeRule,
    rules: Mapping[str, MergeRule],
    newest_by: str | None,
) -> list[MergedRecord]:
    check_rule("default", default, newest_by)
    if not isinstance(rules, Mapping):
        raise _univo.invalid_option("rules", "a dict from a field to its rule")
    if isinstance(groups, (str, Mapping, Group)) or not isinstance(groups, Iterable):
        raise _univo.invalid_option("groups", GROUPS)
    for rule in rules.values():
        check_rule("rules", rule, newest_by)
    path = id_field.split(".") if id_field is not None else []
    for name in {id_field, *path[:1]}.intersection(rules):
        raise _univo.invalid_option("rules", f"no rule for {name!r}: the first ID is kept")

    stored: dict[object, Mapping[str, Any]] = {}
    lasting = isinstance(records, (list, tuple))
    for position, record in enumerate(records):
        if not isinstance(record, Mapping):
            raise _univo.invalid_option(
                "records",
                "the dicts that were grouped, one per record: a DataFrame gives them with "
                '`to_dicts()` in Polars, `to_dict("records")` in pandas',
            )
        key = identifier(record, path) if path else position
        if not isinstance(key, Hashable) or is_missing(key):
            raise _univo.invalid_option(
                "records", f"records with an ID: record {position} has none"
            )
        if key in stored:
            raise _univo.invalid_option(
                "records", f"one record for each ID: record {position} repeats an earlier one"
            )
        stored[key] = record if lasting else snapshot(record)

    merged = []
    grouped: set[RecordId] = set()
    seen: set[str] = set()
    for number, group in enumerate(groups):
        given = group.members if isinstance(group, Group) else group
        if isinstance(given, (str, Mapping)) or not isinstance(given, Iterable):
            raise _univo.invalid_option("groups", GROUPS)
        members = tuple(given)
        if not members:
            raise _univo.invalid_option("groups", "groups of at least one record ID")
        # IDs are not printed: they may name persons.
        for place, member in enumerate(members):
            if not isinstance(member, Hashable) or member not in stored:
                raise _univo.invalid_option(
                    "groups", f"IDs of the records: member {place} of group {number} is not one"
                )
            if member in grouped:
                raise _univo.invalid_option(
                    "groups",
                    f"each record once: member {place} of group {number} is already in a group",
                )
            grouped.add(member)
        found = [stored[member] for member in members]
        result = MergedRecord(members, {}, {}, {})
        for name in dict.fromkeys(name for record in found for name in record):
            seen.add(name)
            if path and name == path[0]:
                # The ID, or the object that holds it, stays that of a record.
                result.record[name] = found[0].get(name)
                continue
            held = [(place, record.get(name)) for place, record in enumerate(found)]
            present = [(place, value) for place, value in held if not is_missing(value)]
            rule = rules.get(name, default)
            values = distinct(present)
            result.record[name] = None
            result.sources[name] = ()
            if not values:
                continue
            if callable(rule):
                value = rule([value for _, value in present])
                kept = Value(value, distinct([(-1, value), *present])[0].places[1:])
            elif len(values) == 1:
                kept = values[0]
            elif rule == "most_common":
                kept = most_common(values)
            elif rule == "first":
                kept = values[0]
            elif rule == "longest":
                kept = extreme(values, rule, name, lambda value: len(value.value))
            elif rule == "newest":
                kept = newest(present, values, found, name, newest_by)
            else:
                kept = extreme(values, rule, name, lambda value: value.value)
            result.record[name] = kept.value
            result.sources[name] = tuple(members[place] for place in kept.places)
            if len(values) > 1 or not kept.places:
                left = (value.value for value in values if value.places != kept.places)
                result.discarded[name] = tuple(left)
        merged.append(result)
    if merged:
        for option, names in (("rules", list(rules)), ("newest_by", [newest_by or ""])):
            unknown = [name for name in names if name and name not in seen]
            unknown = [name for name in unknown if not any(name in r for r in stored.values())]
            if unknown:
                expected = f"fields of the records: none has {unknown[0]!r}"
                raise _univo.invalid_option(option, expected)
    return merged


def newest(
    present: list[tuple[int, Any]],
    values: list[Value],
    found: list[Mapping[str, Any]],
    field: str,
    newest_by: str | None,
) -> Value:
    """The value of the newest record that has one; undated records come last."""
    dated = [
        Value(found[place].get(newest_by or ""), [place])
        for place, _ in present
        if not is_missing(found[place].get(newest_by or ""))
    ]
    if not dated:
        return values[0]
    place = extreme(dated, "newest", field, lambda date: date.value).places[0]
    return next(value for value in values if place in value.places)
