#!/usr/bin/env python3
"""Runs bobcat-cli's `measure` example over the showcase benchmark cards.

Frames (the default, headless): each card runs in its own process with a
fixed command script on standard input: `frames 60`, `show memory steady`,
`wheel 195 400 0 600`, `frames 30`, `show memory after-wheel`, `quit`, with a
120 s limit. The `memory` and `frames` lines the example prints are parsed,
and one Markdown table is written to standard output, one row per card: time
to the first frame, heap at the first frame and at `steady`, the highest heap
peak of the run, the footprint at `steady` and after the wheel, the heap after
`closed` (MB), the draw medians of the still frames and of the frames after
the wheel (µs), and the first line the card wrote to standard error. A card
that times out or lacks a reading gets a row saying so, and the run goes on.

Startup (`--startup` headless, `--headed` a window on macOS): the time from
the `decode-start` reading to the end of startup. Before `decode-start` the
example scans the system fonts, reads the bundle and opens the resource
system's disk caches, and a headed run also shows its window and waits until
macOS reports it visible; none of that is counted. The end of startup is the
`first-frame` reading headless; headed it is `first-contentful-paint`, and for
a card that paints no text, image or SVG, `first-paint` once `--fcp-grace`
seconds have passed without a contentful paint. The binary is copied into a
new empty temporary directory first and run from there, because CoreText
walks the executable's directory when its font registry starts, and a build
directory holds many files. Each card has one warm-up run, which fills the
disk code cache and is discarded, then `--runs` runs, each its own process
with `-i CARD --viewport WxH` (headless also `--headless --dpr RATIO`). A run
waits for the end of startup, waits `--settle` seconds, sends
`show memory steady` and `quit`. A run that does not reach the end of startup
within `--timeout` seconds is stopped and noted; a headed run whose window
macOS does not report visible exits on its own after 10 s, and a locked
screen shows no window at all, so `--headed` stops when it finds the screen
locked before a run. One row per card, medians over the runs that reached the
end of startup: startup (median and minimum, ms), headed also the same for
`first-paint`, the process CPU time (ms) and retired instructions (millions)
between `decode-start` and the end of startup, the footprint at the end of
startup, at `steady` and its peak up to `steady`, and the heap at `steady`
(MB). `--json PATH` writes every reading, stage and window line of every run,
the warm-up included, with the one-minute load average when each run started.

The headless device-pixel ratio defaults to 2, so a 390x844 viewport has the
device pixels of the same window on a Retina display.

Build the cards with `pnpm --filter @explorer/showcase build` and the example
with `cargo build --release -p bobcat-cli --example measure` first.

Usage:  python3 crates/bobcat-cli/scripts/measure-cards.py
            [--binary PATH] [--cards DIR] [--viewport WxH] [--dpr RATIO]
            [--startup | --headed] [--runs N] [--settle S] [--timeout S]
            [--fcp-grace S] [--json PATH]
            [CARD_ID ...]
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import IO, Callable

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
STARTUP_COLUMNS = [
    "card",
    "startup ms median",
    "startup ms min",
    "CPU ms",
    "instructions M",
    "footprint at startup MB",
    "footprint steady MB",
    "footprint peak MB",
    "heap steady MB",
    "runs",
    "note",
]
HEADED_COLUMNS = [*STARTUP_COLUMNS[:3], "first-paint ms median", *STARTUP_COLUMNS[3:]]
CONTENTFUL = "first-contentful-paint"
FIRST_PAINT = "first-paint"
FIRST_FRAME = "first-frame"
DECODE_START = "decode-start"

Fields = dict[str, str]


class MissingReading(Exception):
    pass


def parse_fields(line: str) -> Fields:
    return dict(part.split("=", 1) for part in line.split()[1:] if "=" in part)


def megabytes(value: str) -> str:
    return f"{int(value) / 1048576:.1f}"


def cell(text: str) -> str:
    return text.replace("|", "\\|")


def row(cells: list[str], columns: list[str] = COLUMNS) -> str:
    padded = cells + [""] * (len(columns) - len(cells))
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


Reading = dict[str, "str | int"]


@dataclass
class Run:
    readings: list[Reading] = field(default_factory=list)
    stages: list[Reading] = field(default_factory=list)
    windows: list[Reading] = field(default_factory=list)
    stderr: list[str] = field(default_factory=list)
    note: str = ""
    exit: int | None = None
    warmup: bool = False
    startup_label: str | None = None
    startup_ms: int | None = None
    load_average: float = 0.0

    def reading(self, label: str) -> Reading | None:
        return next((fields for fields in self.readings if fields.get("label") == label), None)

    def value(self, label: str, key: str) -> int | None:
        fields = self.reading(label)
        found = None if fields is None else fields.get(key)
        return found if isinstance(found, int) else None

    def since_decode(self, label: str, key: str) -> int | None:
        end, start = self.value(label, key), self.value(DECODE_START, key)
        return None if end is None or start is None else end - start

    def record(self, line: str) -> None:
        kind, _, _ = line.partition(" ")
        target = {"memory": self.readings, "stage": self.stages, "window": self.windows}.get(kind)
        if target is not None:
            fields = parse_fields(line)
            target.append(
                {key: int(v) if v.lstrip("-").isdigit() else v for key, v in fields.items()}
            )


def forward(stream: IO[str], lines: queue.Queue[str | None]) -> None:
    for line in stream:
        lines.put(line.rstrip("\n"))
    lines.put(None)


def collect(stream: IO[str], into: list[str]) -> None:
    for line in stream:
        if line.strip():
            into.append(line.rstrip("\n"))


def read_until(
    lines: queue.Queue[str | None], run: Run, deadline: float, done: Callable[[], bool]
) -> bool:
    while not done():
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return True
        try:
            line = lines.get(timeout=remaining)
        except queue.Empty:
            return True
        if line is None:
            return False
        run.record(line)
    return True


def screen_locked() -> bool:
    try:
        root = subprocess.run(
            ["ioreg", "-n", "Root", "-d1"], capture_output=True, text=True, timeout=10, check=False
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return '"CGSSessionScreenIsLocked"=Yes' in root.stdout


class ScreenLocked(Exception):
    pass


def stop(process: subprocess.Popen[str], patience: float) -> int:
    try:
        return process.wait(timeout=patience)
    except subprocess.TimeoutExpired:
        process.kill()
        return process.wait()


def startup_run(binary: Path, bundle: Path, options: argparse.Namespace) -> Run:
    arguments = [str(binary), "-i", bundle.as_uri(), "--viewport", options.viewport]
    if not options.headed:
        arguments += ["--headless", "--dpr", options.dpr]
    process = subprocess.Popen(
        arguments,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    assert process.stdin is not None and process.stdout is not None
    run = Run(load_average=os.getloadavg()[0])
    lines: queue.Queue[str | None] = queue.Queue()
    threading.Thread(target=forward, args=(process.stdout, lines), daemon=True).start()
    errors = threading.Thread(target=collect, args=(process.stderr, run.stderr), daemon=True)
    errors.start()
    deadline = time.monotonic() + options.timeout
    first = FIRST_PAINT if options.headed else FIRST_FRAME
    painted = lambda: run.reading(first) is not None  # noqa: E731
    contentful = lambda: run.reading(CONTENTFUL) is not None  # noqa: E731

    running = read_until(lines, run, deadline, painted)
    if options.headed and running and painted() and not contentful():
        grace = min(deadline, time.monotonic() + options.fcp_grace)
        running = read_until(lines, run, grace, contentful)
    if not painted():
        if running:
            occluded = any(window.get("occluded") == "true" for window in run.windows)
            run.note = f"no {first} after {options.timeout:g} s" + (
                "; the window was occluded" if occluded else ""
            )
            process.kill()
        run.exit = stop(process, options.timeout)
        run.note = run.note or f"exited with code {run.exit} before {first}"
        if options.headed and screen_locked():
            run.note += "; the screen was locked"
        errors.join(timeout=1)
        return run
    running = read_until(lines, run, time.monotonic() + options.settle, lambda: False)
    if running:
        try:
            process.stdin.write("show memory steady\nquit\n")
            process.stdin.flush()
        except OSError:
            pass
        running = read_until(lines, run, time.monotonic() + options.timeout, lambda: False)
    if running:
        run.note = f"still running {options.timeout:g} s after `quit`"
        process.kill()
    run.exit = stop(process, options.timeout)
    errors.join(timeout=1)
    if options.headed:
        run.startup_label = CONTENTFUL if contentful() else FIRST_PAINT
    else:
        run.startup_label = FIRST_FRAME
    run.startup_ms = run.since_decode(run.startup_label, "elapsed_ms")
    return run


def number(values: list[int], scale: float = 1.0, digits: int = 0, pick=statistics.median) -> str:
    return f"{pick(values) / scale:.{digits}f}" if values else "-"


def startup_row(card: str, runs: list[Run], headed: bool) -> list[str]:
    timed = [run for run in runs if run.startup_ms is not None]

    def present(values: list[int | None]) -> list[int]:
        return [value for value in values if value is not None]

    def at(label: str | None, key: str) -> list[int]:
        return present([run.value(label or str(run.startup_label), key) for run in timed])

    def counted(key: str) -> list[int]:
        return present([run.since_decode(str(run.startup_label), key) for run in timed])

    startup = [run.startup_ms for run in timed if run.startup_ms is not None]
    notes = []
    fallback = sum(1 for run in timed if run.startup_label == FIRST_PAINT)
    if fallback:
        notes.append(f"no contentful paint in {fallback} runs: first-paint used")
    notes.extend(f"run {index}: {run.note}" for index, run in enumerate(runs, 1) if run.note)
    stderr = next((line for run in runs for line in run.stderr), "")
    if stderr:
        notes.append(stderr.strip()[:100])
    mib = 1048576
    first_paint = present([run.since_decode(FIRST_PAINT, "elapsed_ms") for run in timed])
    return [
        card,
        number(startup, digits=1),
        number(startup, pick=min),
        *([number(first_paint, digits=1)] if headed else []),
        number(counted("cpu_us"), scale=1000, digits=1),
        number(counted("instructions"), scale=1e6),
        number(at(None, "footprint"), scale=mib, digits=1),
        number(at("steady", "footprint"), scale=mib, digits=1),
        number(at("steady", "footprint_peak"), scale=mib, digits=1),
        number(at("steady", "heap_live"), scale=mib, digits=1),
        f"{len(timed)}/{len(runs)}",
        "; ".join(notes),
    ]


def measure_startup(
    binary: Path, bundle: Path, options: argparse.Namespace, cards: list[dict[str, object]]
) -> list[str]:
    card = bundle.name.removesuffix(BUNDLE_SUFFIX)
    runs: list[Run] = []
    for _ in range(options.runs + 1):
        if options.headed and screen_locked():
            raise ScreenLocked(card)
        runs.append(startup_run(binary, bundle, options))
    runs[0].warmup = True
    cards.append({"card": card, "bundle": str(bundle), "runs": [asdict(run) for run in runs]})
    return startup_row(card, runs[1:], options.headed)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Run the measure example over the showcase benchmark cards."
    )
    parser.add_argument("--binary", default="target/release/examples/measure")
    parser.add_argument("--cards", default="packages/explorer-showcase/dist/benchmark")
    parser.add_argument("--viewport", default="390x844")
    parser.add_argument("--dpr", help="headless device-pixel ratio (default: 2)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--startup", action="store_true", help="measure the headless startup")
    mode.add_argument("--headed", action="store_true", help="measure the window's startup")
    parser.add_argument("--runs", type=int, default=5, help="measured runs per card (startup)")
    parser.add_argument("--settle", type=float, default=2.0, help="seconds before `steady`")
    parser.add_argument("--timeout", type=float, default=30.0, help="seconds to wait per step")
    parser.add_argument("--fcp-grace", type=float, default=5.0, help="seconds past first-paint")
    parser.add_argument("--json", type=Path, help="write every reading of every run (startup)")
    parser.add_argument("card_ids", nargs="*", metavar="CARD_ID")
    options = parser.parse_args()
    if options.headed and options.dpr is not None:
        parser.error("--dpr is headless only; a window uses its display's scale factor")
    if not (options.headed or options.startup) and options.json is not None:
        parser.error("--json writes the startup runs; add --startup or --headed")
    if options.runs < 1:
        parser.error("--runs takes a positive count")
    options.dpr = options.dpr or "2"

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

    if not (options.headed or options.startup):
        print(row(COLUMNS))
        print("|" + "---|" * len(COLUMNS))
        for bundle in bundles:
            print(row(measure(binary, bundle, options.viewport, options.dpr)), flush=True)
        return 0

    columns = HEADED_COLUMNS if options.headed else STARTUP_COLUMNS
    print(row(columns, columns))
    print("|" + "---|" * len(columns))
    raw: list[dict[str, object]] = []
    report = {
        "binary": str(binary),
        "mode": "headed" if options.headed else "headless",
        "viewport": options.viewport,
        "dpr": None if options.headed else options.dpr,
        "runs": options.runs,
        "settle_s": options.settle,
        "timeout_s": options.timeout,
        "fcp_grace_s": options.fcp_grace,
        "cards": raw,
    }
    with tempfile.TemporaryDirectory(prefix="bobcat-measure-") as directory:
        copy = Path(directory) / binary.name
        shutil.copy2(binary, copy)
        for bundle in bundles:
            try:
                print(row(measure_startup(copy, bundle, options, raw), columns), flush=True)
            except ScreenLocked as locked:
                print(
                    f"measure-cards: the screen is locked, so no window can be shown; stopped "
                    f"before a run of {locked}",
                    file=sys.stderr,
                )
                return 1
            finally:
                if options.json is not None:
                    options.json.write_text(json.dumps(report, indent=1) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
