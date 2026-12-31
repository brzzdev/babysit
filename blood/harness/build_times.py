#!/usr/bin/env python3
"""Times builds of both versions from copies of their source: cold, then after a one-line edit.

Each figure is the median of `REPEATS` builds, as wall clock and CPU time.
"""

import os
import resource
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from fakes import REPO

BLOOD_BUILD = ["blood", "build", "--release", "--opt", "z", "--lto", "full", "-o", "babysit"]
BLOOD_BUILD_FAST = ["blood", "build", "--release", "-o", "babysit"]
BLOOD_CHECK = ["blood", "check"]
CARGO_BUILD = ["cargo", "build", "--release", "--locked"]
CARGO_CHECK = ["cargo", "check", "--locked"]
EDITED = "is locked by another babysit run"
REPEATS = 3


def timed(command: list[str], source: Path, env: dict[str, str]) -> tuple[float, float]:
    """The wall clock and CPU seconds the command takes."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    started = time.perf_counter()
    subprocess.run(command, cwd=source, env={**os.environ, **env}, check=True, capture_output=True)
    wall = time.perf_counter() - started
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return wall, after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime


def edit(path: Path, number: int) -> None:
    """Changes one message, so a build has a real difference to compile."""
    text = path.read_text()
    assert EDITED in text
    path.write_text(text.replace(EDITED, f"{EDITED} {number}"))


def cell(times: list[tuple[float, float]]) -> str:
    wall, cpu = (statistics.median(each) for each in zip(*times, strict=True))
    return f"{wall:.1f} s ({cpu:.1f} s CPU)"


def main() -> None:
    print("| Command | Cold | After an edit |\n| --- | ---: | ---: |")
    for command, version, run in (
        (CARGO_CHECK, REPO, "src/run.rs"),
        (CARGO_BUILD, REPO, "src/run.rs"),
        (BLOOD_CHECK, REPO / "blood", "src/run.blood"),
        (BLOOD_BUILD, REPO / "blood", "src/run.blood"),
        (BLOOD_BUILD_FAST, REPO / "blood", "src/run.blood"),
    ):
        cold, edited = [], []
        for number in range(REPEATS):
            with tempfile.TemporaryDirectory() as root:
                source = Path(root) / "source"
                shutil.copytree(version, source, ignore=shutil.ignore_patterns(".git", "target"))
                env = {"BLOOD_CACHE_DIR": f"{root}/blood-cache", "CARGO_TARGET_DIR": f"{root}/target"}
                cold.append(timed(command, source, env))
                edit(source / run, number)
                edited.append(timed(command, source, env))
        print(f"| `{' '.join(command)}` | {cell(cold)} | {cell(edited)} |", flush=True)


if __name__ == "__main__":
    main()
