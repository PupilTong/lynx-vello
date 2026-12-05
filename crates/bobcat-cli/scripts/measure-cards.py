#!/usr/bin/env python3
"""Runs bobcat-cli's `measure` example over the showcase benchmark cards.

Each card runs in its own process with a fixed command script on standard
input: `frames 60`, `show memory steady`, `wheel 195 400 0 600`, `frames 30`,
`show memory after-wheel`, `quit`, with a 120 s limit. The `memory` and
`frames` lines the example prints are parsed, and one Markdown table is
written to standard output, one row per card: time to the first frame, heap
at the first frame and at `steady`, the highest heap peak of the run, the
footprint at `steady` and after the wheel, the heap after `closed` (MB), the
draw medians of the still frames and of the frames after the wheel (µs), and
the first line the card wrote to standard error. A card that times out or
lacks a reading gets a row saying so, and the run goes on.

Build the cards with `pnpm --filter @explorer/showcase build` and the example
with `cargo build --release -p bobcat-cli --example measure` first.

Usage:  python3 crates/bobcat-cli/scripts/measure-cards.py
            [--binary PATH] [--cards DIR] [--viewport WxH] [--dpr RATIO]
            [CARD_ID ...]
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

SCRIPT = (
    "frames 60\n"
    "show memory steady\n"
    "wheel 195 400 0 600\n"
    "frames 30\n"
    "show memory after-wheel\n"
    "quit\n"
)
TIMEOUT_SECONDS = 120
BUNDLE_SUFFIX = ".web.bundle"
COLUMNS = [
    "card",
    "first-frame ms",
    "heap first-frame MB",
    "heap steady MB",
    "heap peak MB",
    "footprint steady MB",
    "footprint after-wheel MB",
    "heap closed MB",
    "draw still µs",
    "draw after-wheel µs",
    "stderr",
]

Fields = dict[str, str]


class MissingReading(Exception):
    pass


def parse_fields(line: str) -> Fields:
    return dict(part.split("=", 1) for part in line.split()[1:] if "=" in part)


def megabytes(value: str) -> str:
    return f"{int(value) / 1048576:.1f}"


def cell(text: str) -> str:
    return text.replace("|", "\\|")


def row(cells: list[str]) -> str:
    padded = cells + [""] * (len(COLUMNS) - len(cells))
    return "| " + " | ".join(cell(text) for text in padded) + " |"


def reading(memory: dict[str, Fields], label: str, key: str) -> str:
    value = memory.get(label, {}).get(key)
    if value is None:
        raise MissingReading(f"no {key} at {label}")
    return value


def measure(binary: Path, bundle: Path, viewport: str, dpr: str) -> list[str]:
    card = bundle.name.removesuffix(BUNDLE_SUFFIX)
    arguments = [
        str(binary),
        "-i",
        bundle.as_uri(),
        "--headless",
        "--viewport",
        viewport,
        "--dpr",
        dpr,
    ]
    try:
        done = subprocess.run(
            arguments,
            input=SCRIPT,
            capture_output=True,
            text=True,
            timeout=TIMEOUT_SECONDS,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return [card, f"timed out after {TIMEOUT_SECONDS} s"]

    memory: dict[str, Fields] = {}
    frames: list[Fields] = []
    for line in done.stdout.splitlines():
        if line.startswith("memory label="):
            fields = parse_fields(line)
            memory[fields["label"]] = fields
        elif line.startswith("frames count="):
            frames.append(parse_fields(line))
    errors = [line.strip() for line in done.stderr.splitlines() if line.strip()]
    stderr = errors[0][:120] if errors else ""

    try:
        peaks = [int(fields["heap_peak"]) for fields in memory.values() if "heap_peak" in fields]
        if not peaks:
            raise MissingReading("no memory readings")
        if len(frames) < 2:
            raise MissingReading(f"{len(frames)} of 2 frames lines")
        return [
            card,
            reading(memory, "first-frame", "elapsed_ms"),
            megabytes(reading(memory, "first-frame", "heap_live")),
            megabytes(reading(memory, "steady", "heap_live")),
            megabytes(str(max(peaks))),
            megabytes(reading(memory, "steady", "footprint")),
            megabytes(reading(memory, "after-wheel", "footprint")),
            megabytes(reading(memory, "closed", "heap_live")),
            frames[0].get("draw_us_median", "-"),
            frames[1].get("draw_us_median", "-"),
            stderr,
        ]
    except MissingReading as missing:
        status = f"exit {done.returncode}"
        return [card, f"{missing} ({status})", *[""] * (len(COLUMNS) - 3), stderr]


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Run the measure example over the showcase benchmark cards."
    )
    parser.add_argument("--binary", default="target/release/examples/measure")
    parser.add_argument("--cards", default="packages/explorer-showcase/dist/benchmark")
    parser.add_argument("--viewport", default="390x844")
    parser.add_argument("--dpr", default="3")
    parser.add_argument("card_ids", nargs="*", metavar="CARD_ID")
    options = parser.parse_args()

    binary = Path(options.binary).resolve()
    if not binary.is_file():
        print(f"measure-cards: no binary at {binary}", file=sys.stderr)
        return 1
    cards = Path(options.cards).resolve()
    bundles = sorted(cards.glob(f"*{BUNDLE_SUFFIX}")) if cards.is_dir() else []
    if options.card_ids:
        wanted = set(options.card_ids)
        bundles = [b for b in bundles if b.name.removesuffix(BUNDLE_SUFFIX) in wanted]
        unknown = wanted - {b.name.removesuffix(BUNDLE_SUFFIX) for b in bundles}
        if unknown:
            print(f"measure-cards: no card named {', '.join(sorted(unknown))}", file=sys.stderr)
            return 1
    if not bundles:
        print(f"measure-cards: no {BUNDLE_SUFFIX} files in {cards}", file=sys.stderr)
        return 1

    print(row(COLUMNS))
    print("|" + "---|" * len(COLUMNS))
    for bundle in bundles:
        print(row(measure(binary, bundle, options.viewport, options.dpr)), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
