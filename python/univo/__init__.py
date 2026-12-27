"""Fast, local duplicate detection for your data."""

from typing import TYPE_CHECKING

from univo._univo import __version__
from univo.errors import (
    DuplicateIdError,
    IndexCompatibilityError,
    InvalidParameterError,
    InvalidRecordError,
    InvalidSchemaError,
    ModelIntegrityError,
    ModelUnavailableError,
    ResourceLimitError,
    SchemaMismatchError,
    UnivoError,
)

__all__ = [
    "Decision",
    "DuplicateIdError",
    "Exact",
    "Finder",
    "Group",
    "Groups",
    "IndexCompatibilityError",
    "InvalidParameterError",
    "InvalidRecordError",
    "InvalidSchemaError",
    "Match",
    "MergedRecord",
    "ModelIntegrityError",
    "ModelUnavailableError",
    "Report",
    "ResourceLimitError",
    "Schema",
    "SchemaMismatchError",
    "SuggestedSchema",
    "Text",
    "UnivoError",
    "Weights",
    "__version__",
    "suggest_schema",
]


def __getattr__(name: str) -> object:
    if name in {
        "Decision",
        "Finder",
        "Group",
        "Groups",
        "Schema",
        "Text",
        "Exact",
        "Match",
        "MergedRecord",
        "Report",
        "SuggestedSchema",
        "Weights",
        "suggest_schema",
    }:
        from univo import _api

        value = getattr(_api, name)
        globals()[name] = value
        return value
    raise AttributeError(f"module univo has no attribute {name!r}")


if TYPE_CHECKING:
    from univo._api import (
        Decision,
        Exact,
        Finder,
        Group,
        Groups,
        Match,
        MergedRecord,
        Report,
        Schema,
        SuggestedSchema,
        Text,
        Weights,
        suggest_schema,
    )
