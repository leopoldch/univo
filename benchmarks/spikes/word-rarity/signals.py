"""Signals of one pair of texts, for the word-rarity spike.

Two families, kept apart because they cost the product very differently:

- **corpus-independent**: computed from the two texts alone. The first ones
  are Univo's own, ported here so that they can be recombined, and checked
  against the engine on every pair by `word_rarity.py`: edit similarity,
  trigram Jaccard, acronym, distinct words (`docs/reference/scoring.md`).
  The others are new: numbers, alphanumeric references and word alignment.
- **corpus-dependent**: word rarity, which needs the document frequency of
  every word of the corpus the pair belongs to (`Rarity`).

A prototype: nothing here is used by Univo.
"""

from __future__ import annotations

import math
import re
import unicodedata
from collections import Counter
from collections.abc import Iterable
from dataclasses import dataclass
from functools import lru_cache

# The constants of crates/univo-core/src/{acronym,distinct,lexical}.rs.
SKIPPABLE = frozenset(
    (
        "a",
        "an",
        "and",
        "at",
        "au",
        "aux",
        "d",
        "da",
        "das",
        "de",
        "degli",
        "dei",
        "del",
        "della",
        "der",
        "des",
        "di",
        "die",
        "do",
        "dos",
        "du",
        "e",
        "en",
        "et",
        "for",
        "fur",
        "für",
        "i",
        "in",
        "l",
        "la",
        "le",
        "les",
        "och",
        "of",
        "og",
        "on",
        "per",
        "pour",
        "the",
        "und",
        "van",
        "von",
        "y",
        "zu",
        "à",
    )
)
MAX_EDIT_CHARS = 64
MAX_WORDS = 16
MAX_INITIALS_SPACES = 20
MIN_PREFIX_CHARS = 3
# A text with more numbers than this is a table, not a name: it has none.
MAX_NUMBERS = 16
ACRONYM_CHARS = range(5, 11)
ACRONYM_PUNCTUATION = ".-&'\u2019"
DIGITS = re.compile(r"[0-9]+")


def normalize(text: str) -> str:
    """NFC and full case folding, as a text field with `case_fold`."""
    folded = unicodedata.normalize("NFC", text).casefold()
    return unicodedata.normalize("NFC", folded)


def is_word_character(character: str) -> bool:
    # Rust's `char::is_alphanumeric` also takes the marks Unicode calls
    # alphabetic, such as the vowel signs of Indic scripts.
    return character.isalnum() or unicodedata.category(character) in ("Mc", "Mn", "Nl", "No")


def words(text: str) -> list[str]:
    """Runs of letters and digits."""
    found, start = [], -1
    for at, character in enumerate(text):
        if is_word_character(character):
            if start < 0:
                start = at
        elif start >= 0:
            found.append(text[start:at])
            start = -1
    if start >= 0:
        found.append(text[start:])
    return found


def levenshtein(left: str, right: str) -> int:
    if left == right:
        return 0
    if len(left) < len(right):
        left, right = right, left
    previous = list(range(len(right) + 1))
    for row, a in enumerate(left, start=1):
        current = [row]
        for column, b in enumerate(right, start=1):
            current.append(
                min(previous[column - 1] + (a != b), previous[column] + 1, current[-1] + 1)
            )
        previous = current
    return previous[-1]


def edit_similarity(left: str, right: str) -> float | None:
    """`1 - levenshtein / max(len)`, or None over 64 characters."""
    longest = max(len(left), len(right))
    if longest > MAX_EDIT_CHARS:
        return None
    return 1.0 if longest == 0 else 1.0 - levenshtein(left, right) / longest


def trigrams(text: str) -> frozenset[str]:
    padded = f"  {text}  "
    return frozenset(padded[at : at + 3] for at in range(len(padded) - 2))


def jaccard(left: frozenset[str], right: frozenset[str]) -> float:
    union = len(left | right)
    return len(left & right) / union if union else 0.0


@lru_cache(maxsize=1 << 18)
def related(a: str, b: str) -> bool:
    """Two words Univo takes for one: equal, one beginning the other with 3
    characters or more, or an edit similarity of 0.8 or more."""
    if a == b:
        return True
    if (a.startswith(b) and len(b) >= MIN_PREFIX_CHARS) or (
        b.startswith(a) and len(a) >= MIN_PREFIX_CHARS
    ):
        return True
    short, long = sorted((len(a), len(b)))
    edits = long // 5
    if long > MAX_EDIT_CHARS or edits == 0 or long - short > edits:
        return False
    return levenshtein(a, b) <= edits


@dataclass(frozen=True)
class Name:
    """One normalized text and what is read from it once."""

    text: str
    words: tuple[str, ...]
    content: tuple[str, ...]
    description: bool
    numbers: frozenset[str]
    references: frozenset[str]
    trigrams: frozenset[str]

    @staticmethod
    @lru_cache(maxsize=1 << 17)
    def of(raw: str) -> Name:
        text = normalize(raw)
        found = tuple(words(text))
        content = tuple(word for word in found if word not in SKIPPABLE)
        squashed = squash(text)
        return Name(
            text=text,
            words=found,
            content=content,
            description=text.count(" ") >= MAX_INITIALS_SPACES or len(content) > MAX_WORDS,
            numbers=numbers(text),
            references=frozenset(
                word
                for word in squashed
                if len(word) >= 4 and not word.isdigit() and any(c.isdigit() for c in word)
            ),
            trigrams=trigrams(text),
        )


def numbers(text: str) -> frozenset[str]:
    """Every run of digits of a text, without leading zeros: `kdl40v4100`
    holds 40 and 4100, `2026-0001` holds 2026 and 1."""
    runs = DIGITS.findall(text)
    if len(runs) > MAX_NUMBERS:
        return frozenset()
    return frozenset(run.lstrip("0") or "0" for run in runs)


def squash(text: str) -> list[str]:
    """Words once the hyphens, slashes and dots inside them are removed:
    `ps-lx350h` and `pslx350h` are one reference."""
    joined = re.sub(r"(?<=\w)[-/.](?=\w)", "", text)
    return words(joined)


def acronym(text: str) -> str | None:
    text = text.strip()
    if not text or any(character.isspace() for character in text):
        return None
    kept = [character for character in text if character not in ACRONYM_PUNCTUATION]
    if not all(is_word_character(character) for character in kept):
        return None
    spelled = "".join(kept).lower()
    return spelled if len(spelled) in ACRONYM_CHARS else None


def initials(name: Name) -> set[str]:
    if name.text.count(" ") >= MAX_INITIALS_SPACES:
        return set()
    spelled = {
        "".join(word[0] for word in name.words).lower(),
        "".join(word[0] for word in name.content).lower(),
    }
    return {found for found in spelled if len(found) in ACRONYM_CHARS}


def is_acronym(left: Name, right: Name) -> bool:
    """One text spells the initials of the other's words."""
    return any(
        (short := acronym(a.text)) is not None and short in initials(b)
        for a, b in ((left, right), (right, left))
    )


def own_words(left: Name, right: Name) -> tuple[list[str], list[str]]:
    """The content words of each name related to none of the other's."""
    return (
        [word for word in left.content if not any(related(word, other) for other in right.content)],
        [word for word in right.content if not any(related(word, other) for other in left.content)],
    )


def distinct_words(left: Name, right: Name) -> bool:
    """Univo's rule: a shared content word, and a content word of its own on
    each side. Never for descriptions."""
    if left.description or right.description:
        return False
    if not any(word in right.content for word in left.content):
        return False
    own_left, own_right = own_words(left, right)
    return bool(own_left) and bool(own_right)


def lexical(left: Name, right: Name) -> tuple[float, float | None, float]:
    """Univo's lexical similarity, with the edit similarity and the trigram
    Jaccard it is the larger of."""
    edit = edit_similarity(left.text, right.text)
    overlap = jaccard(left.trigrams, right.trigrams)
    return max(edit or 0.0, overlap), edit, overlap


def plain(name: Name) -> frozenset[str]:
    """The content words of a name that hold no digit."""
    return frozenset(word for word in name.content if not DIGITS.search(word))


def conflict(left: frozenset[str], right: frozenset[str]) -> bool:
    """Each side holds a value the other does not."""
    return bool(left - right) and bool(right - left)


def independent(raw_left: str, raw_right: str) -> dict[str, float]:
    """The corpus-independent signals of a pair of texts."""
    left, right = Name.of(raw_left), Name.of(raw_right)
    similarity, edit, overlap = lexical(left, right)
    own_left, own_right = own_words(left, right)
    matched_left, matched_right = (
        len(left.content) - len(own_left),
        len(right.content) - len(own_right),
    )
    total = len(left.content) + len(right.content)
    contained = [
        matched / len(side.content)
        for matched, side in ((matched_left, left), (matched_right, right))
        if side.content
    ]
    return {
        "lexical": similarity,
        "edit": edit or 0.0,
        "trigrams": overlap,
        "acronym": float(is_acronym(left, right)),
        "distinct": float(distinct_words(left, right)),
        # Both texts are names: each holds a content word without a digit,
        # which a date, a postcode or an identifier does not.
        "named": float(bool(plain(left)) and bool(plain(right))),
        # Word alignment: the share of content words with a related word on
        # the other side, over both names and over the better-covered one.
        "word_overlap": (matched_left + matched_right) / total if total else 0.0,
        "word_containment": max(contained, default=0.0),
        # Numbers: every run of digits, wherever it is written.
        "number_conflict": float(conflict(left.numbers, right.numbers)),
        "number_agreement": float(bool(left.numbers) and left.numbers == right.numbers),
        # References: words mixing letters and digits, such as `rtx4090`.
        "reference_conflict": float(conflict(left.references, right.references)),
        "reference_agreement": float(bool(left.references & right.references)),
    }


class Rarity:
    """Word rarity in one corpus: `1` for a word seen in one text only, `0`
    for a word of every text, from the document frequency of content words."""

    def __init__(self, texts: Iterable[str]) -> None:
        self.frequency: Counter[str] = Counter()
        self.texts = 0
        for text in texts:
            self.texts += 1
            self.frequency.update(set(Name.of(text).content))
        self.scale = math.log(self.texts + 1) if self.texts else 1.0

    def of(self, word: str) -> float:
        """Inverse document frequency over its largest value, in `[0, 1]`."""
        if not self.texts:
            return 1.0
        seen = max(self.frequency.get(word, 0), 1)
        return math.log((self.texts + 1) / seen) / self.scale

    def signals(self, raw_left: str, raw_right: str) -> dict[str, float]:
        """The corpus-dependent signals of a pair of texts."""
        left, right = Name.of(raw_left), Name.of(raw_right)
        own_left, own_right = own_words(left, right)
        weight = {word: self.of(word) for word in {*left.content, *right.content}}
        mass_left = sum(weight[word] for word in left.content)
        mass_right = sum(weight[word] for word in right.content)
        own = sum(weight[word] for word in own_left) + sum(weight[word] for word in own_right)
        shared_left = mass_left - sum(weight[word] for word in own_left)
        shared_right = mass_right - sum(weight[word] for word in own_right)
        shared = [
            weight[word]
            for side, others in ((left, own_left), (right, own_right))
            for word in side.content
            if word not in others
        ]
        contained = [
            part / mass
            for part, mass in ((shared_left, mass_left), (shared_right, mass_right))
            if mass > 0
        ]
        total = mass_left + mass_right
        return {
            # Word alignment again, each word counting for its rarity.
            "rare_overlap": (total - own) / total if total > 0 else 0.0,
            "rare_containment": max(contained, default=0.0),
            # The rarest word of its own each side has; the smaller of the
            # two, so 0 unless both sides have one.
            "own_rarity": min(
                max((weight[word] for word in own_left), default=0.0),
                max((weight[word] for word in own_right), default=0.0),
            ),
            # The rarest word the two names share.
            "shared_rarity": max(shared, default=0.0),
        }
