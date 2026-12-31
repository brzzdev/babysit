#!/usr/bin/env python3
"""Benchmarks builds of babysit against each other, printing Markdown tables.

Every build runs the same work against the same fake CLIs, one run of each build in turn, so a busy
moment falls on all of them. CPU time and memory come from the kernel's accounting of the process.
"""

import argparse
import json
import os
import statistics
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

from fakes import CLIS, Fakes, Reply, fixture, target_url

BYTES_PER_KB = 1_000
BYTES_PER_MB = 1_000_000
COMMENTS_PER_PAGE = 100
FAKES_ALONE = "The CLI calls alone"
PAGES = 20
PULL = target_url("github/resolve")
SNAPSHOT = "seen.json"
POLL_ONCE = ["--snapshot", SNAPSHOT, "--timeout", "0", PULL]
TIMED_OUT = 3
PARAGRAPH = (
    "This path drops the lock before the rename, so a second run can read the old file. "
    'Take `lock` first, as in:\n\n```rust\nlet lock = Lock::take(&path)?;\nprintln!("held");\n```\n\n'
    "It's the same shape as the fix in *snapshot_file.rs* \u2014 worth a test? \U0001f512\n\n"
)
PARAGRAPHS = 4
WARM_UPS = 2


@dataclass(frozen=True)
class Workload:
    name: str
    args: list[str]
    replies: list[Reply]
    exit_code: int
    runs: int


@dataclass(frozen=True)
class Run:
    wall_ms: float
    cpu_ms: float
    peak_mb: float


def large_pull_request() -> list[Reply]:
    """The recorded poll with its comments grown to `PAGES` full pages, and its other connections done."""
    recorded = fixture("github/poll")
    head, body = recorded.out.split(b"\r\n\r\n" if b"\r\n\r\n" in recorded.out else b"\n\n", 1)
    template = json.loads(body)
    comment = template["data"]["node"]["comments"]["nodes"][0]
    pages = []
    for page in range(PAGES):
        first = page * COMMENTS_PER_PAGE
        template["data"]["node"]["comments"] = {
            "nodes": [
                {**comment, "body": PARAGRAPH * PARAGRAPHS, "fullDatabaseId": str(number)}
                for number in range(first, first + COMMENTS_PER_PAGE)
            ],
            "pageInfo": {"endCursor": f"page-{page}", "hasNextPage": page < PAGES - 1},
        }
        body = json.dumps(template, ensure_ascii=False, separators=(",", ":")).encode()
        pages.append(Reply(head + b"\r\n\r\n" + body))
        for skipped in ("baseRef", "dismissals", "reviews", "reviewThreads"):
            template["data"]["node"].pop(skipped, None)
    return pages


def workloads(runs: int) -> list[Workload]:
    resolve = fixture("github/resolve")
    return [
        Workload("Start and print the version", ["--version"], [], 0, runs),
        Workload("Poll one pull request", POLL_ONCE, [resolve, fixture("github/poll")], TIMED_OUT, runs),
        Workload(f"Poll one with {PAGES * COMMENTS_PER_PAGE:,} comments", POLL_ONCE, [resolve, *large_pull_request()], TIMED_OUT, runs // 3),
    ]


def measured(command: list[str | Path], env: dict[str, str], exit_code: int) -> Run:
    null = [(os.POSIX_SPAWN_OPEN, stream, os.devnull, os.O_RDWR, 0) for stream in (1, 2)]
    started = time.perf_counter()
    child = os.posix_spawn(command[0], [str(word) for word in command], env, file_actions=null)
    _, status, usage = os.wait4(child, 0)
    wall = time.perf_counter() - started
    code = os.waitstatus_to_exitcode(status)
    if code != exit_code:
        sys.exit(f"{command} exited {code}, not {exit_code}")
    # macOS counts `ru_maxrss` in bytes, and Linux in kilobytes.
    unit = 1 if sys.platform == "darwin" else 1024
    return Run(wall * 1_000, (usage.ru_utime + usage.ru_stime) * 1_000, usage.ru_maxrss * unit / BYTES_PER_MB)


def fakes_alone(fakes: Fakes, calls: int) -> Run:
    """The cost of a workload's CLI calls, which every build pays."""
    runs = [measured([fakes.bin / CLIS["github"]], fakes.env, 0) for _ in range(calls)]
    return Run(sum(run.wall_ms for run in runs), sum(run.cpu_ms for run in runs), max(run.peak_mb for run in runs))


def measure(workload: Workload, builds: dict[str, Path], fakes: Fakes) -> dict[str, list[Run]]:
    """Each build's runs, each starting from the snapshot its own first run saved."""
    fakes.load(workload.replies)
    runs: dict[str, list[Run]] = {name: [] for name in builds}
    if workload.replies:
        runs[FAKES_ALONE] = []
    for number in range(WARM_UPS + workload.runs):
        for name, results in runs.items():
            fakes.rewind()
            if name == FAKES_ALONE:
                run = fakes_alone(fakes, len(workload.replies))
            else:
                work = fakes.root / name
                work.mkdir(exist_ok=True)
                os.chdir(work)
                run = measured([builds[name], *workload.args], fakes.env, workload.exit_code)
            if number >= WARM_UPS:
                results.append(run)
    saved = {path.read_bytes() for path in fakes.root.glob(f"*/{SNAPSHOT}")}
    if len(saved) > 1:
        sys.exit(f"{workload.name}: the builds saved different snapshots")
    return runs


def table(workload: Workload, runs: dict[str, list[Run]]) -> str:
    lines = [
        f"### {workload.name}\n",
        f"{workload.runs} runs of each, {len(workload.replies)} CLI calls a run, {sum(len(reply.out) for reply in workload.replies) / BYTES_PER_MB:.1f} MB of replies.\n",
        "| Build | CPU, median | CPU, fastest | Wall clock, median | Wall clock, fastest | Peak memory |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for name, results in runs.items():
        cpu, wall = ([getattr(run, field) for run in results] for field in ("cpu_ms", "wall_ms"))
        peak = statistics.median(run.peak_mb for run in results)
        lines.append(
            f"| {name} | {statistics.median(cpu):.1f} ms | {min(cpu):.1f} ms "
            f"| {statistics.median(wall):.1f} ms | {min(wall):.1f} ms | {peak:.1f} MB |"
        )
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("build", nargs="+", metavar="NAME=PATH", help="a build to measure")
    parser.add_argument("--runs", type=int, default=60, help="runs of each build on the small workloads")
    given = parser.parse_args()
    builds = {name: Path(path).resolve() for name, path in (build.split("=", 1) for build in given.build)}
    print("### Binary size\n\n| Build | Size |\n| --- | ---: |")
    for name, path in builds.items():
        print(f"| {name} | {path.stat().st_size / BYTES_PER_KB:,.0f} KB |")
    print()
    with tempfile.TemporaryDirectory() as root:
        for number, workload in enumerate(workloads(given.runs)):
            print(table(workload, measure(workload, builds, Fakes(Path(root).resolve() / str(number)))), flush=True)
        os.chdir("/")
    return 0


if __name__ == "__main__":
    sys.exit(main())
