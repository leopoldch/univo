"""The real texts of large_texts.py, one per line, from their publishers.

    python benchmarks/comparison/text_corpora.py DIRECTORY [geonames] [agnews]

writes `DIRECTORY/texts/*.txt`, to be given as `UNIVO_BENCH_DATA=DIRECTORY`,
and checks them against the files that were measured:

- `geonames`: 1,500,000 distinct names of places, drawn from allCountries.zip
  of GeoNames (423 MB, CC BY 4.0). GeoNames replaces this file every day and
  keeps no former one: a new download gives other names, which is said.
- `agnews`: the 119,921 distinct training texts of AG News, at a pinned
  revision. Its page gives the licence as unknown, and describes the data as
  provided for research and other non-commercial activity.
- `agmix`, written with `agnews`: 950,000 texts, each the first half of an
  article and the second half of another. They are not real texts.

No text is redistributed in this repository. `agnews` needs `pyarrow`.
"""

from __future__ import annotations

import hashlib
import io
import random
import sys
import urllib.request
import zipfile
from pathlib import Path

GEONAMES = "https://download.geonames.org/export/dump/allCountries.zip"
AG_NEWS = (
    "https://huggingface.co/datasets/fancyzhx/ag_news/resolve/"
    "eb185aade064a813bc0b7f42de02595523103ca4/data/train-00000-of-00001.parquet"
)
SHA256 = {
    # As published on 2026-12-25.
    "allCountries.zip": "ee0a1fd0445a400824768bf87aa2947a3b65d57830efa82fbfebf0ddbf936879",
    "train.parquet": "fc508d6d9868594e3da960a8cfeb63ab5a4746598b93428c224397080c1f52ee",
    "geonames.txt": "78c1b114381dec15c03c9bcef4dda8d0c307417a2eb9309bcea030b7fe2911ce",
    "agnews.txt": "f68a5deebc1e348193e4a06da675ed214fcb490062697d8636ea8017aa4d11ef",
    "agmix.txt": "76c4be7859d3c4f1374168e56b7bb829a0cd0631578b669a917080874091468d",
}


def check(path: Path, content: bytes) -> bool:
    same = hashlib.sha256(content).hexdigest() == SHA256[path.name]
    print(path, "as measured" if same else "NOT the file that was measured", flush=True)
    return same


def fetch(url: str, path: Path) -> bytes:
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        with urllib.request.urlopen(url, timeout=600) as response:
            path.write_bytes(response.read())
    return path.read_bytes()


def write(path: Path, texts: list[str], end: str = "") -> None:
    content = ("\n".join(texts) + end).encode()
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)
    check(path, content)


def geonames(directory: Path) -> None:
    path = directory / "src" / "geonames" / "allCountries.zip"
    content = fetch(GEONAMES, path)
    check(path, content)
    names = set()
    with zipfile.ZipFile(io.BytesIO(content)) as archive, archive.open("allCountries.txt") as rows:
        for row in rows:
            name = row.decode().split("\t")[1].strip()
            if len(name) > 3:
                names.add(name)
    drawn = sorted(names)
    random.Random(1).shuffle(drawn)
    write(directory / "texts" / "geonames.txt", drawn[:1_500_000])


def agnews(directory: Path) -> None:
    import pyarrow.parquet as pq

    path = directory / "src" / "agnews" / "train.parquet"
    content = fetch(AG_NEWS, path)
    if not check(path, content):
        raise SystemExit(f"delete {path} and retry")
    rows = pq.read_table(io.BytesIO(content))["text"].to_pylist()
    texts = list(dict.fromkeys(" ".join(text.split()) for text in rows))
    write(directory / "texts" / "agnews.txt", texts)

    words = [text.split() for text in texts]
    rng = random.Random(3)
    joined: dict[tuple[int, int], str] = {}
    while len(joined) < 950_000:
        first, second = rng.sample(range(len(words)), 2)
        if (first, second) not in joined:
            head, tail = words[first], words[second]
            joined[first, second] = " ".join(head[: len(head) // 2] + tail[len(tail) // 2 :])
    write(directory / "texts" / "agmix.txt", list(joined.values()), "\n")


def main() -> int:
    if len(sys.argv) < 2:
        raise SystemExit("usage: text_corpora.py DIRECTORY [geonames] [agnews]")
    directory = Path(sys.argv[1])
    for name in sys.argv[2:] or ["geonames", "agnews"]:
        {"geonames": geonames, "agnews": agnews}[name](directory)
    return 0


if __name__ == "__main__":
    sys.exit(main())
