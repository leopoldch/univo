"""A producer of the Arrow C stream interface, in ctypes.

The structures of the specification, filled by hand: the tests need no
library that exports them, and can also build streams that are wrong.
https://arrow.apache.org/docs/format/CStreamInterface.html
"""

from __future__ import annotations

import ctypes
import struct
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field
from typing import Any

_P = ctypes.c_void_p
_I = ctypes.c_int64
_RELEASE = ctypes.CFUNCTYPE(None, _P)
_FILL = ctypes.CFUNCTYPE(ctypes.c_int, _P, _P)
_ERROR = ctypes.CFUNCTYPE(_P, _P)


class _Schema(ctypes.Structure):
    _fields_ = [
        ("format", ctypes.c_char_p),
        ("name", ctypes.c_char_p),
        ("metadata", ctypes.c_char_p),
        ("flags", _I),
        ("n_children", _I),
        ("children", _P),
        ("dictionary", _P),
        ("release", _P),
        ("private_data", _P),
    ]


class _Array(ctypes.Structure):
    _fields_ = [
        ("length", _I),
        ("null_count", _I),
        ("offset", _I),
        ("n_buffers", _I),
        ("n_children", _I),
        ("buffers", _P),
        ("children", _P),
        ("dictionary", _P),
        ("release", _P),
        ("private_data", _P),
    ]


class _Stream(ctypes.Structure):
    _fields_ = [
        ("get_schema", _P),
        ("get_next", _P),
        ("get_last_error", _P),
        ("release", _P),
        ("private_data", _P),
    ]


@dataclass
class Column:
    """A column by its raw parts; a buffer is bytes, or ``None`` for null."""

    format: str
    length: int
    buffers: Sequence[bytes | None]
    children: dict[str, Column] = field(default_factory=dict)
    dictionary: Column | None = None
    offset: int = 0
    null_count: int = -1
    names: list[str] | None = None  # Of the children, instead of their keys.


def bits(values: Sequence[object]) -> bytes:
    packed = bytearray((len(values) + 7) // 8)
    for row, value in enumerate(values):
        packed[row // 8] |= bool(value) << (row % 8)
    return bytes(packed)


def validity(values: Sequence[object]) -> bytes:
    return bits([value is not None for value in values])


def numbers(format: str, values: Sequence[float | None]) -> Column:
    codes = {"c": "b", "C": "B", "s": "h", "S": "H", "i": "i", "I": "I", "l": "q", "L": "Q"}
    code = {**codes, "f": "f", "g": "d"}[format]
    data = struct.pack(f"={len(values)}{code}", *(value or 0 for value in values))
    return Column(format, len(values), [validity(values), data])


def texts(values: Sequence[str | None], format: str = "u") -> Column:
    encoded = [(value or "").encode() for value in values]
    if format == "vu":
        views, long = b"", b""
        for text in encoded:
            if len(text) <= 12:
                views += struct.pack("=i12s", len(text), text)
            else:
                views += struct.pack("=i4sii", len(text), text[:4], 0, len(long))
                long += text
        sizes = struct.pack("=q", len(long))
        return Column(format, len(values), [validity(values), views, long, sizes])
    ends = [0]
    for text in encoded:
        ends.append(ends[-1] + len(text))
    offsets = struct.pack(f"={len(ends)}{'i' if format == 'u' else 'q'}", *ends)
    return Column(format, len(values), [validity(values), offsets, b"".join(encoded)])


def table(length: int, columns: dict[str, Column]) -> Column:
    return Column("+s", length, [None], columns)


class Producer:
    """Exports ``batches``, all of the type of the first or of ``like``, then an error if any.

    ``released`` counts the structures given back, by kind.
    """

    def __init__(
        self, *batches: Column, like: Column | None = None, error: str | None = None
    ) -> None:
        self.batches = batches
        self.like = like or batches[0]
        self.error = None if error is None else ctypes.create_string_buffer(error.encode())
        self.released = {"schema": 0, "array": 0, "stream": 0}
        self.given = {"schema": 0, "array": 0, "stream": 0}
        self._alive: list[Any] = []

    def _keep(self, value: Any) -> Any:
        self._alive.append(value)
        return value

    def _callback(self, kind: Any, function: Callable[..., Any]) -> int | None:
        return ctypes.cast(self._keep(kind(function)), _P).value

    def _release(self, kind: str, structure: Any) -> int | None:
        def release(pointer: int) -> None:
            self.released[kind] += 1
            structure.from_address(pointer).release = None

        return self._callback(_RELEASE, release)

    def _pointers(self, addresses: Sequence[int | None]) -> int:
        return ctypes.addressof(self._keep((_P * max(len(addresses), 1))(*addresses)))

    def _schema(self, column: Column, name: str = "") -> _Schema:
        names = column.names or column.children
        children = [
            ctypes.addressof(self._schema(child, name))
            for name, child in zip(names, column.children.values(), strict=True)
        ]
        schema: _Schema = self._keep(_Schema(column.format.encode(), name.encode(), None, 2))
        schema.n_children = len(children)
        schema.children = self._pointers(children)
        if column.dictionary is not None:
            schema.dictionary = ctypes.addressof(self._schema(column.dictionary))
        return schema

    def _array(self, column: Column) -> _Array:
        children = [ctypes.addressof(self._array(child)) for child in column.children.values()]
        buffers = [
            None
            if buffer is None
            else ctypes.addressof(self._keep(ctypes.create_string_buffer(buffer, len(buffer) + 1)))
            for buffer in column.buffers
        ]
        array: _Array = self._keep(_Array(column.length, column.null_count, column.offset))
        array.n_buffers, array.n_children = len(buffers), len(children)
        array.buffers, array.children = self._pointers(buffers), self._pointers(children)
        if column.dictionary is not None:
            array.dictionary = ctypes.addressof(self._array(column.dictionary))
        return array

    def __arrow_c_stream__(self, requested_schema: object = None) -> object:
        remaining = iter(self.batches)

        def give(kind: str, structure: Any, value: Any, out: int) -> int:
            value.release = self._release(kind, structure)
            self.given[kind] += 1
            ctypes.memmove(out, ctypes.addressof(value), ctypes.sizeof(value))
            return 0

        def get_schema(_: int, out: int) -> int:
            return give("schema", _Schema, self._schema(self.like), out)

        def get_next(_: int, out: int) -> int:
            batch = next(remaining, None)
            if batch is not None:
                return give("array", _Array, self._array(batch), out)
            if self.error is not None:
                return 5
            ctypes.memset(out, 0, ctypes.sizeof(_Array))
            return 0

        def get_last_error(_: int) -> int | None:
            return None if self.error is None else ctypes.addressof(self.error)

        stream = self._keep(_Stream())
        stream.get_schema = self._callback(_FILL, get_schema)
        stream.get_next = self._callback(_FILL, get_next)
        stream.get_last_error = self._callback(_ERROR, get_last_error)
        stream.release = self._release("stream", _Stream)
        self.given["stream"] += 1
        new = ctypes.pythonapi.PyCapsule_New
        new.restype, new.argtypes = ctypes.py_object, [_P, ctypes.c_char_p, _P]
        self._name = b"arrow_array_stream"
        capsule: object = new(ctypes.addressof(stream), self._name, None)
        return capsule
