#!/usr/bin/env python3
"""Compares the Rust and Blood versions of babysit from the outside.

Both run the same steps against the same replies, and must agree on exit code, stdout, stderr, the
calls they make, and the bytes of every file they leave. The Rust version is the reference.
"""

import argparse
import calendar
import copy
import fcntl
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

from fakes import FIXTURES, Fakes, Reply, fixture, opened, sealed, target_url

SNAPSHOT = "seen.json"
RUN = ["--snapshot", SNAPSHOT, "--timeout", "0"]
SHOWN_AFTER = 160
SHOWN_BEFORE = 80
SHOWN_DIFFERENCES = 5
STEP_LIMIT_SECONDS = 20
WORKERS = 8

GITHUB_PR = target_url("github/resolve")
GITHUB_ISSUE = target_url("github/resolve_issue")
GITLAB_MR = target_url("gitlab/resolve")
GITLAB_ISSUE = target_url("gitlab/resolve_issue")
GITLAB_PIPELINE = target_url("gitlab/resolve_pipeline")
GITLAB_JOB = "https://gitlab.com/gitlab-org/gitlab/-/jobs/12"
SLACK_THREAD = "https://brzz.slack.com/archives/C0BABYSIT01/p1792500000000100"


@dataclass(frozen=True)
class Step:
    args: list[str]
    replies: list[Reply] = field(default_factory=list)
    unread: bool = False
    """Whether nothing reads stdout, so writing to it breaks the pipe."""


@dataclass(frozen=True)
class Scenario:
    name: str
    steps: list[Step]
    files: dict[str, str] = field(default_factory=dict)
    directories: tuple[str, ...] = ()
    git_config: dict[str, str] = field(default_factory=dict)
    links: dict[str, str] = field(default_factory=dict)
    locked: bool = False
    modes: dict[str, int] = field(default_factory=dict)
    remotes: dict[str, str] | None = None


def one(name: str, args: list[str], replies: list[Reply] | None = None, **rest) -> Scenario:
    return Scenario(name, [Step(args, replies or [])], **rest)


def fixtures(forge: str, prefix: str) -> list[str]:
    return sorted(f"{forge}/{path.stem}" for path in (FIXTURES / forge / "fixtures").glob(f"{prefix}*.http"))


# --- Scenarios -----------------------------------------------------------------------------------


def argument_scenarios() -> Iterator[Scenario]:
    url = GITHUB_PR
    lines = [
        [], ["--help"], ["-h"], ["-hx"], ["-h=3"], ["--version"], ["-V"], ["-Vh"], ["-xy"], ["-"], ["--"], ["---"],
        ["--="], ["--=x"], ["--é"], ["-é"], ["--help=x"], ["--version", "--nope"], ["--nope", "--version"],
        ["forget"], ["forget", "--help"], ["forget", "-V"], ["forget", "--version"], ["forget", "x"], ["forget", "-x"],
        ["forget", "--", "x"], ["forget", "forget"], ["forget", "--snap", "x"], ["forget", "--helpp"],
        ["forget", "--zzz"], ["forget", "--brief"], ["forget", "--snapshot"], ["forget", "--snapshot", "x", "x"],
        ["forget", "--snapshot", "x", "--snapshot", "y"], ["forgot"], ["--brief", "forget"], ["--", "forget"],
        ["--snapshot"], ["--snapshot", "--"], ["--snapshot", ""], ["--snapshot=", url], ["--snapshot", "x"], [url],
        ["--snapshot", "x", "--snapshot", "y", url], ["--snapshot", "x", ""], ["--snapshot", "x", "-", url],
        ["--snapshot", "x", "--", "--help"], ["--snapshot", "-x", url], ["--snapshot", "x", url, "-q"],
        ["--brief=1", "--snapshot", "x"], ["--brief", "--brief"], ["--on", "--snapshot", "x", url],
        ["--interval", "0", "--help"], ["--interval", "0", "--nope"], ["--interval", "0", "foo"],
        ["foo", "--interval", "0"], ["foo", "--nope"], ["--interval", "1s", "--interval", "zz"],
        ["--interval", "0s", "--snapshot", "x", url], ["--interval=", "--snapshot", "x", url],
        ["--out=", "--snapshot", "x", url], ["--timeout", "1s", "--brief", "--nope"],
        ["--interval", "18446744073709551615s", "--snapshot", "x", url],
        ["--timeout", "9223372036854775807s", "--snapshot", "x", url],
        ["--timeout", "0", "--snapshot", "x"],
        ["foo", "--zzz"], [url, "--zzz"], ["--on", "--unti"], ["--on", "zz", "--zzz"], ["--on", "ci.*", "--unti"],
        ["--interval", "1s", "--interval", "2s", "--zzz"], ["--interval", "0", "--unti"], ["--out", "", "--zzz"],
        ["--snapshot", "x", "--zzz", url], ["forget", "--snapshot", "x", "--zzz"], ["foo", "--brief=1"],
        ["foo", "--snapshot", "x", "--brief=1"], [url, "--snapshot", "x", "--brief=1"], ["--timeout", "--brief=1"],
        ["--brief", "--brief=1"], ["--brief", "--help=1"], ["--snapshot", "x", "--version=1"], ["forget", "--help=1"],
        ["forget", "--snapshot", "x", "--help=1"], ["forget", "--snapshot", "--", "x"], ["forget", "--snapshot", "x", "--snapshot", "y", "--help=1"],
        *([f"--{typo}", "x"] for typo in ("brie", "hel", "in", "interva", "n", "o", "snap", "timeou", "unti", "ver", "zzz")),
        *(["--timeout", given, "--snapshot", "x"] for given in ("", "s", "1", "+1s", "1.5m", "1d", "1 s", "5é", "307445734561825861m")),
    ]  # fmt: skip
    for line in lines:
        yield one(f"arguments {line}", line)

    targets = [
        "#0", "#01", "#", "!", "!7x", "7", "#99999999999999999999",
        "http://github.com/o/r/pull/1", "https://github.com/o/r/pull/1/", "https://github.com/o/r/pull/1/files",
        "https://github.com/o/r/pull/1?a=b", "https://github.com/o/r/pull/1#x", "https://github.com/o/r/pull/x",
        "https://github.com/o/r/pull/01", "https://github.com:443/o/r/pull/1", "https://GitHub.com/o/r/pull/1",
        "https://u@github.com/o/r/pull/1", "https://github.com/o/../pull/1", "https://github.com/o/r/pulls/1",
        "https://-a.com/o/r/pull/1", "https://a..b/o/r/pull/1", "https:///o/r/pull/1", "https://github.com/o/pull/1",
        "https://gitlab.com/g/p/-/merge_requests/0", "https://gitlab.com/g/-/merge_requests/1",
        "https://gitlab.com/g/s/t/p/-/work_items/1x", "https://gitlab.com/g/p/-/tree/1", "https://gitlab.com:0/g/p/-/jobs/x",
        "https://gitlab.com:99999/g/p/-/jobs/1", "https://a.slack.com/archives/C1/p1", "https://a.slack.com/archives/c1/p1792500000000100",
        "https://a.slack.com/archives/C1/p1792500000000100?thread_ts=x", "https://a.slack.com/archives/C1/q1792500000000100",
        "https://a.slack.com/archives/C1/p1792500000000100?thread_ts=1792500000.000100&cid=C2",
        "https://a.slack.com:1/archives/C1/p1792500000000100", "https://a.slack.com/archives/C1/p1792500000000100#x",
    ]  # fmt: skip
    for target in targets:
        yield one(f"target {target}", [*RUN, target])


RULES = [
    "", " ", "*", "ci.*", "ci.settled colour=red,green", "ci.settled colour=blue", "ci.finished colour=amber", "comment.*", "comment.created",
    "comment.created actor=@human", "comment.* actor=@bot", "thread.* actor=@me", "* actor=!@me", "*.created", "c*", "nope", "nope.*",
    "actor=paul", "actor=!paul,@bot", "actor=@nope", "actor=", "actor", "=x", "kind=ci", "colour=red colour=green", "review.submitted state=approved",
    "review.* state=approved,commented", "state=approved", "review.submitted state=nope", "ci.* actor=@human", "thread.opened path=src/*",
    "thread.opened path='a b'", 'thread.opened path="a,b"', "thread.opened path='a", "thread.opened path=a'b'c", "ci.* ci.*", "ci.settled check=x",
    "ci.settled  colour=red ", "CI.settled", "ci.settled colour=Red", "ci.settled colour=red,", "ci.settled colour=,red", "state.*", "merge.*",
    "* actor='a b'", "* actor=\u00a0", "ci.settled\u00a0colour=red", "head.pushed actor=x", "review.withdrawn subject=x", "review.* actor=@human,@bot",
    "thread.replied actor=[bot]", "* body=x", "ci.absent", "ci.absent colour=red", "comment.edited actor=@human", "thread.*",
]  # fmt: skip
CONDITIONS = [
    "", "*", "colour=green", "colour=green,red,amber", "colour=blue", "colour=", "state=closed", "state=merged,closed", "state=open", "state=nope",
    "merge=clean", "merge=clean,behind,conflicted", "merge=nope", "unresolved_threads=0", "unresolved_threads=1", "unresolved_threads=-1",
    "unresolved_threads=x", "unresolved_threads=0,1", "absent_ci=true", "absent_ci=false", "absent_ci=1", "colour=green merge=clean",
    "colour=green colour=red", "state=open unresolved_threads=0 merge=clean", "nope=1", "colour", "colour=!green", "colour=null", "merge=null",
    "colour='green'", "state=open ", "threads=0",
]  # fmt: skip


def forge_states() -> dict[str, tuple[str, list[Reply], dict[str, list[Reply]]]]:
    """Each kind of target: its URL, the replies resolving it, and its polls by name."""
    after_poll = {
        "github/poll_page_1": ["github/poll_page_2", "github/thread_comments"],
        "gitlab/poll": ["gitlab/commit"],
        "gitlab/poll_fork": ["gitlab/poll_fork_jobs"],
        "gitlab/poll_head_pipeline_deleted": ["gitlab/poll_head_pipeline_deleted_jobs"],
        "gitlab/poll_merged": ["gitlab/commit_merged"],
        "gitlab/poll_page_1": ["gitlab/poll_page_2", "gitlab/commit"],
        "slack/poll_page_1": ["slack/poll_page_2"],
    }

    def polls(names: list[str]) -> dict[str, list[Reply]]:
        return {name: [fixture(each) for each in (name, *after_poll.get(name, []))] for name in names}

    return {
        "github change": (GITHUB_PR, [fixture("github/resolve")], polls(fixtures("github", "poll"))),
        "github issue": (GITHUB_ISSUE, [fixture("github/resolve_issue")], polls(["github/issue_poll", "github/poll_not_found"])),
        "gitlab change": (GITLAB_MR, [fixture("gitlab/resolve")], polls(fixtures("gitlab", "poll"))),
        "gitlab issue": (GITLAB_ISSUE, [fixture("gitlab/resolve_issue")], polls(["gitlab/issue_poll", "gitlab/poll_not_found"])),
        "gitlab job": (GITLAB_JOB, [fixture("gitlab/job_running")], polls(fixtures("gitlab", "job"))),
        "gitlab pipeline": (GITLAB_PIPELINE, [fixture("gitlab/resolve_pipeline")], polls(fixtures("gitlab", "pipeline"))),
        "slack": (SLACK_THREAD, [], polls(fixtures("slack", "poll"))),
    }  # fmt: skip


class Baselines:
    """The snapshot files that first runs of the reference save, each made once."""

    def __init__(self, reference: Path, fakes: Fakes) -> None:
        self.reference = reference
        self.fakes = fakes
        self.saved: dict[tuple[str, str], str] = {}

    def files(self, kind: str, name: str) -> dict[str, str]:
        """The files a run on `kind` starts from after a first poll of `name`, or none if that saves nothing."""
        if (kind, name) not in self.saved:
            url, resolve, polls = forge_states()[kind]
            work = self.fakes.root / "seed"
            run_step(self.reference, self.fakes, Step([*RUN, url], resolve + polls[name]), work)
            saved = work / SNAPSHOT
            self.saved[kind, name] = saved.read_text() if saved.exists() else ""
            shutil.rmtree(work)
        text = self.saved[kind, name]
        return {SNAPSHOT: text} if text else {}


def poll_scenarios(baselines: Baselines) -> Iterator[Scenario]:
    """Every recorded poll on its own, then after every other of its kind."""
    for kind, (url, resolve, polls) in forge_states().items():
        for after, replies in polls.items():
            yield Scenario(f"{kind}: {after} twice", [Step([*RUN, url], resolve + replies)] * 2)
            for before in polls:
                files = baselines.files(kind, before)
                if files and before != after:
                    yield one(f"{kind}: {before} then {after}", [*RUN, "--brief", url], resolve + replies, files=files)


def flag_scenarios(baselines: Baselines) -> Iterator[Scenario]:
    states = forge_states()
    walks = [
        ("github change", "github/poll_fresh_head", "github/poll_red"),
        ("github change", "github/poll", "github/poll_thread_opened"),
        ("gitlab change", "gitlab/poll_unreviewed", "gitlab/poll_commented"),
        ("slack", "slack/poll", "slack/poll_replied"),
    ]
    viewers = {"github change": "github/viewer", "gitlab change": "gitlab/viewer", "slack": "slack/viewer"}
    for kind, before, after in walks:
        url, resolve, polls = states[kind]
        files = baselines.files(kind, before)
        for flag in ("--on", "--ignore"):
            for rule in RULES:
                viewer = [fixture(viewers[kind])] if "@me" in rule else []
                yield one(f"{kind} {flag} {rule!r}", [*RUN, flag, rule, url], resolve + viewer + polls[after], files=files)
        for condition in CONDITIONS:
            yield one(f"{kind} --until {condition!r}", [*RUN, "--until", condition, url], resolve + polls[after], files=files)
        together = ["--on", "ci.*", "--on", "*.created", "--ignore", "* actor=@bot", "--until", "state=merged"]
        yield one(f"{kind} rules together", [*RUN, *together, url], resolve + polls[after], files=files)
    issue, resolve_issue, issue_polls = states["github issue"]
    for condition in CONDITIONS:
        yield one(f"issue --until {condition!r}", [*RUN, "--until", condition, issue], resolve_issue + issue_polls["github/issue_poll"])


# --- Mutations -----------------------------------------------------------------------------------

REPLACEMENTS = [None, "OTHER", 0, []]
# A mistyped position, which Rust reads as a thread without one and Blood refuses.
LENIENT_POSITION = re.compile(r"threads\.\d+\.(line ('OTHER'|\[\])|path (0|\[\]))$")
RESOLVE_KEYS = {"html_url", "id", "iid", "node_id", "pull_request", "web_url"}
STATE_WORDS = {
    "conclusion": ["ACTION_REQUIRED", "CANCELLED", "FAILURE", "NEUTRAL", "SKIPPED", "STALE", "SUCCESS", "TIMED_OUT"],
    "mergeStateStatus": ["BEHIND", "BLOCKED", "CLEAN", "UNKNOWN"],
    "mergeable": ["CONFLICTING", "MERGEABLE", "UNKNOWN"],
    "state": ["APPROVED", "CLOSED", "DISMISSED", "ERROR", "EXPECTED", "MERGED", "OPEN", "PENDING", "SUCCESS", "closed", "locked", "merged", "opened"],
    "status": ["CANCELED", "CREATED", "FAILED", "MANUAL", "RUNNING", "SKIPPED", "SUCCESS", "WAITING"],
    "__typename": ["Bot", "CheckRun", "ClosedEvent", "Mannequin", "ReopenedEvent", "StatusContext", "User"],
}  # fmt: skip


def mutations(document: object) -> Iterator[tuple[str, object]]:
    """The document with one value replaced, dropped, or repeated, for each distinct field in it."""

    def places(value: object, path: tuple) -> Iterator[tuple]:
        entries = value.items() if isinstance(value, dict) else enumerate(value) if isinstance(value, list) else ()
        for key, child in entries:
            yield (*path, key)
            yield from places(child, (*path, key))

    seen = set()
    for path in places(document, ()):
        field_path = tuple("*" if isinstance(key, int) else key for key in path)
        if field_path in seen:
            continue
        seen.add(field_path)
        words = STATE_WORDS.get(path[-1], [])
        for change in [*REPLACEMENTS, *words, "drop", "repeat"]:
            changed = copy.deepcopy(document)
            parent = changed
            for key in path[:-1]:
                parent = parent[key]
            if change == "drop":
                del parent[path[-1]]
            elif change == [] and isinstance(parent[path[-1]], dict | None):
                # Rust reads an array as an object's fields in order, which no forge sends.
                continue
            elif change == 0 and path[-1] == "__typename":
                # Rust reads a number as a variant's index, which no forge sends.
                continue
            elif change == "repeat":
                if not isinstance(parent, list):
                    continue
                parent.append(copy.deepcopy(parent[path[-1]]))
            else:
                parent[path[-1]] = change
            yield f"{'.'.join(map(str, path))} {change!r}", changed


def mutated(reply: Reply) -> Iterator[tuple[str, Reply]]:
    head, document = opened(reply)
    for change, document in mutations(document):
        yield change, sealed(head, document, reply.code, reply.err)


def mutation_scenarios(baselines: Baselines) -> Iterator[Scenario]:
    states = forge_states()
    chosen = [
        ("github change", "github/poll", "github/poll_red"),
        ("github change", "github/poll_green", "github/poll_required_classic"),
        ("github issue", "github/issue_poll", "github/issue_poll"),
        ("gitlab change", "gitlab/poll_unreviewed", "gitlab/poll"),
        ("gitlab change", "gitlab/poll", "gitlab/poll_thread_open"),
        ("gitlab issue", "gitlab/issue_poll", "gitlab/issue_poll"),
        ("gitlab job", "gitlab/job_running", "gitlab/job_finished"),
        ("gitlab pipeline", "gitlab/pipeline_failed", "gitlab/pipeline_failed"),
        ("slack", "slack/poll", "slack/poll_edited"),
        ("slack", "slack/poll", "slack/poll_bot"),
    ]
    for kind, before, after in chosen:
        url, resolve, polls = states[kind]
        files = baselines.files(kind, before)
        for change, reply in mutated(polls[after][0]):
            yield one(f"{kind}: {after} with {change}", [*RUN, url], [*resolve, reply, *polls[after][1:]], files=files)
    for kind, name in (("github change", "github/resolve"), ("gitlab change", "gitlab/resolve"), ("gitlab job", "gitlab/job_running")):
        url, _, polls = states[kind]
        for change, reply in mutated(fixture(name)):
            if name.endswith("resolve") and re.split(r"[. ]", change)[0] not in RESOLVE_KEYS:
                continue
            yield one(f"{name} with {change}", [*RUN, url], [reply, *next(iter(polls.values()))])


def snapshot_scenarios(baselines: Baselines) -> Iterator[Scenario]:
    """Snapshot files with one value changed, read back by a run and by `forget`."""
    states = forge_states()
    for kind, before, after in (
        ("github change", "github/poll", "github/poll_red"),
        ("gitlab change", "gitlab/poll", "gitlab/poll_commented"),
    ):
        url, resolve, polls = states[kind]
        for change, document in mutations(json.loads(baselines.files(kind, before)[SNAPSHOT])):
            if LENIENT_POSITION.search(change):
                continue
            text = json.dumps(document, ensure_ascii=False)
            yield one(f"{kind} snapshot with {change}", [*RUN, url], resolve + polls[after], files={SNAPSHOT: text})
    url, resolve, polls = states["github change"]
    fresh = json.loads(baselines.files("github change", "github/poll_fresh_head")[SNAPSHOT])
    for absence in (*({"since": since} for since in (0, 1.0, -1, "yesterday")), {"since": 1, "x": 1}, {}, "reported", {"reported": None}, "nope", True, 5, []):
        for entry in fresh["targets"].values():
            entry["snapshot"].setdefault("reported", {})["absence"] = absence
        args = [*RUN, "--until", "absent_ci=true", url]
        yield one(f"snapshot with absence {absence!r}", args, resolve + polls["github/poll_fresh_head"], files={SNAPSHOT: json.dumps(fresh)})
    unpaired = baselines.files("github change", "github/poll")[SNAPSHOT].replace('"forge_id": "', '"forge_id": "\\ud800')
    yield one("snapshot with an unpaired surrogate", [*RUN, url], resolve + polls["github/poll"], files={SNAPSHOT: unpaired})
    for value in (r'"\ud800"', r'{"\udc00": 1}', '[1e500]', "1e300", "[[-0.0]]"):
        text = f'{{"version":1,"targets":{{"a":{value}}}}}'
        yield Scenario(f"forgetting a target of {value}", [Step(["forget", "--snapshot", SNAPSHOT])], {SNAPSHOT: text, f"{SNAPSHOT}.tmp": ""})
    for text in ("", "{", "[]", "null", "{}", '{"version":1}', '{"version":2,"targets":{}}', '{"version":1,"targets":[]}', '{"version":1,"targets":{}}x', '{"version":1,"targets":{}}'):
        yield Scenario(f"snapshot {text!r}", [Step(["forget", "--snapshot", SNAPSHOT])], {SNAPSHOT: text})
        yield one(f"snapshot {text!r} read", [*RUN, GITHUB_PR], [fixture("github/resolve"), fixture("github/poll")], files={SNAPSHOT: text})


# --- Files, checkouts, and pacing ----------------------------------------------------------------


def file_scenarios() -> Iterator[Scenario]:
    replies = [fixture("github/resolve"), fixture("github/poll")]
    red = [fixture("github/resolve"), fixture("github/poll_red")]
    out = ["--out", "out.json", GITHUB_PR]
    yield Scenario("--out", [Step([*RUN, *out], replies), Step([*RUN, *out], red)])
    yield one("--out over an earlier envelope", [*RUN, *out], replies, files={"out.json": "old"})
    yield one("--out on a snapshot failure", [*RUN, *out], replies, files={SNAPSHOT: "{", "out.json": "old"})
    for path in (SNAPSHOT, f"./{SNAPSHOT}", f"{SNAPSHOT}.lock", f"{SNAPSHOT}.tmp", "/dev/null", ".", "no/such/dir/out"):
        yield one(f"--out {path}", [*RUN, "--out", path, GITHUB_PR], replies)
    yield one("--out linked to the snapshot", [*RUN, *out], replies, files={SNAPSHOT: "{}"}, links={"out.json": SNAPSHOT})
    yield one("--out linked to the lock", [*RUN, *out], replies, links={"out.json": f"{SNAPSHOT}.lock"})
    yield one("--out's temp file is the snapshot", ["--snapshot", "a.tmp", "--out", "a", "--timeout", "0", GITHUB_PR], replies)
    yield one("a planted temp link", [*RUN, GITHUB_PR], replies, files={"victim": "safe"}, links={f"{SNAPSHOT}.tmp": "victim"})
    yield one("a snapshot in a missing directory", ["--snapshot", "no/such/seen.json", "--timeout", "0", GITHUB_PR], replies)
    yield one("a directory for a snapshot", ["--snapshot", ".", "--timeout", "0", GITHUB_PR], replies)
    yield one("a directory for the temp file", [*RUN, GITHUB_PR], replies, directories=(f"{SNAPSHOT}.tmp",))
    yield one("a directory for --out's temp file", [*RUN, *out], replies, directories=("out.json.tmp",))
    yield one("forgetting a directory's temp file", ["forget", "--snapshot", SNAPSHOT], files={f"{SNAPSHOT}.lock": ""}, directories=(f"{SNAPSHOT}.tmp",))
    yield one("a write-only lock", [*RUN, GITHUB_PR], replies, files={f"{SNAPSHOT}.lock": ""}, modes={f"{SNAPSHOT}.lock": 0o200})
    yield Scenario("an unread envelope", [Step([*RUN, GITHUB_PR], replies, unread=True)])
    yield Scenario("unread help", [Step(["--help"], unread=True)])
    yield one("a held lock", [*RUN, GITHUB_PR], replies, locked=True)
    yield one("a held lock with --out", [*RUN, *out], replies, locked=True)
    yield one("forgetting under a held lock", ["forget", "--snapshot", SNAPSHOT], locked=True)
    yield one("forgetting nothing", ["forget", "--snapshot", SNAPSHOT])
    yield one("forgetting a directory", ["forget", "--snapshot", "."])
    yield Scenario("forgetting a snapshot", [Step([*RUN, GITHUB_PR], replies), Step(["forget", "--snapshot", SNAPSHOT]), Step([*RUN, GITHUB_PR], red)])


def pipeline_page(status: str, more: bool) -> Reply:
    """The recorded pipeline as `status`, with its first job, which decides it, as `status` too."""
    head, document = opened(fixture("gitlab/pipeline_failed"))
    pipeline = document["data"]["project"]["pipeline"]
    pipeline |= {"finishedAt": pipeline["finishedAt"] if status == "SUCCESS" else None, "status": status}
    pipeline["jobs"]["nodes"][0] |= {"allowFailure": False, "status": status}
    pipeline["jobs"]["pageInfo"]["hasNextPage"] = more
    return sealed(head, document)


def target_scenarios() -> Iterator[Scenario]:
    resolve, poll = fixture("github/resolve"), fixture("github/poll")
    gitlab, gitlab_poll = fixture("gitlab/resolve"), fixture("gitlab/poll")
    slack = fixture("slack/poll")
    yield one("three forges", [*RUN, GITHUB_PR, GITLAB_MR, SLACK_THREAD], [resolve, gitlab, poll, gitlab_poll, slack])
    yield one("three forges as @me", [*RUN, "--on", "* actor=@me", GITHUB_PR, GITLAB_MR, SLACK_THREAD], [resolve, gitlab, fixture("github/viewer"), fixture("gitlab/viewer"), fixture("slack/viewer"), poll, gitlab_poll, slack])
    yield one("one target twice", [*RUN, GITHUB_PR, GITHUB_PR], [resolve, resolve, poll])
    for name in fixtures("github", "resolve"):
        for number in ("pull/15", "issues/15"):
            url = f"https://github.com/brzzdev/babysit/{number}"
            yield one(f"{number} answered by {name}", [*RUN, url], [fixture(name), poll])
    for name in fixtures("gitlab", "resolve"):
        for url in (GITLAB_MR, GITLAB_ISSUE, GITLAB_PIPELINE):
            yield one(f"{url} answered by {name}", [*RUN, url], [fixture(name), gitlab_poll])
    yield one("a redirect to another host", [*RUN, "https://ghe.example.com/o/r/pull/1"], [resolve, poll])
    pipeline = fixture("gitlab/resolve_pipeline")
    running, finished = [pipeline_page("RUNNING", True), pipeline_page("RUNNING", False)], pipeline_page("SUCCESS", False)
    steps = [Step([*RUN, GITLAB_PIPELINE], [pipeline, *running]), Step([*RUN, GITLAB_PIPELINE], [pipeline, running[0], finished])]
    yield Scenario("a pipeline finishing between pages", steps)
    renamed = Reply(resolve.out.replace(b"brzzdev/babysit", b"brzzdev/renamed"))
    yield Scenario("a renamed repository", [Step([*RUN, GITHUB_PR], [resolve, poll]), Step([*RUN, GITHUB_PR], [renamed, poll])])
    recreated = Reply(resolve.out.replace(b"PR_kwDOVQ0d8c8AAAABJm7W-Q", b"PR_other"))
    yield Scenario("a reused path", [Step([*RUN, GITHUB_PR], [resolve, poll]), Step([*RUN, GITHUB_PR], [recreated, poll])])
    for name in fixtures("github", "poll") + fixtures("gitlab", "poll"):
        for follow in ("gitlab/commit", "gitlab/commit_merged"):
            if name.startswith("gitlab"):
                yield one(f"{name} then {follow}", [*RUN, GITLAB_MR], [gitlab, fixture(name), fixture(follow), fixture("gitlab/poll_fork_jobs")])
    for viewer in ("github/viewer", "github/poll_bad_credentials", "github/poll_rate_limited"):
        yield one(f"@me from {viewer}", [*RUN, "--on", "* actor=@me", GITHUB_PR], [resolve, fixture(viewer), poll])


def failure_scenarios() -> Iterator[Scenario]:
    outs = [
        b"", b"garbage", b"HTTP/2.0 200 OK\r\n", b"HTTP/2.0 200 OK\r\n\r\n", b"HTTP/2.0 200 OK\r\n\r\n{", b"HTTP/2.0 204\r\n\r\n",
        b"HTTP/2.0 500 Oops\r\nretry-after: 7\r\n\r\n{}", b"HTTP/2.0 429 Slow\r\nRetry-After: 90\r\n\r\n{}", b"HTTP/2.0 403 No\r\n\r\n{}",
        b"HTTP/2.0 403 No\r\n\r\n{\"message\":\"You have exceeded a Secondary Rate Limit\"}", b"HTTP/2.0 401 No\r\n\r\n{}", b"HTTP/2.0 410 Gone\r\n\r\n{}",
        b"HTTP/2.0 abc\r\n\r\n{}", b"HTTP/2.0 200 OK\r\n\r\n{\"data\":null}", b"HTTP/2.0 200 OK\r\n\r\n{\"data\":null,\"errors\":[{\"message\":\"Bad\"}]}",
        b"HTTP/2.0 200 OK\nX: y\n\n{\"ok\":false,\"error\":\"ratelimited\"}", b"HTTP/2.0 200 OK\r\n\r\n{\"ok\":false,\"error\":\"invalid_arguments\"}",
        b"HTTP/2.0 200 OK\r\n\r\n{\"ok\":false,\"error\":\"channel_not_found\"}", b"HTTP/2.0 200 OK\r\n\r\n{\"ok\":false}", b"HTTP/2.0 200 OK\r\n\r\n\xff\xfe{}",
    ]  # fmt: skip
    for code in (0, 1, 2, 4, 127):
        for out in outs:
            reply = Reply(out, code, err="  it broke\n")
            yield one(f"github resolve {code} {out!r}", [*RUN, GITHUB_PR], [reply])
            yield one(f"github poll {code} {out!r}", [*RUN, GITHUB_PR], [fixture("github/resolve"), reply])
            yield one(f"gitlab resolve {code} {out!r}", [*RUN, GITLAB_MR], [reply])
            yield one(f"gitlab poll {code} {out!r}", [*RUN, GITLAB_MR], [fixture("gitlab/resolve"), reply])
            yield one(f"slack poll {code} {out!r}", [*RUN, SLACK_THREAD], [reply])


def checkout_scenarios() -> Iterator[Scenario]:
    github, gitlab = "https://github.com/brzzdev/babysit.git", "git@gitlab.com:gitlab-org/cli.git"
    enterprise = "ssh://git@code.example.com:2222/team/app.git"
    token, no_token = Reply(b"secret\n"), Reply(b"", 1)
    layouts: list[tuple[str, dict[str, str], dict[str, str], list[Reply]]] = [
        ("github", {"origin": github}, {}, []),
        ("gitlab", {"origin": gitlab}, {}, []),
        ("both", {"origin": github, "mirror": gitlab}, {}, []),
        ("none", {}, {}, []),
        ("ssh over 443", {"origin": "ssh://git@ssh.github.com:443/o/r.git"}, {}, []),
        ("two github", {"origin": github, "fork": "git@github.com:me/babysit"}, {}, []),
        ("two github, one default", {"origin": github, "fork": "git@github.com:me/babysit"}, {"remote.fork.gh-resolved": "base"}, []),
        ("a default elsewhere", {"origin": github, "fork": "git@github.com:me/babysit"}, {"remote.origin.gh-resolved": "up/stream"}, []),
        ("a default on no remote", {"origin": github}, {"remote.gone.gh-resolved": "base"}, []),
        ("two gitlab", {"origin": gitlab, "upstream": "https://gitlab.com/a/b/c.git"}, {}, []),
        ("two gitlab, one base", {"origin": gitlab, "upstream": "https://gitlab.com/a/b/c.git"}, {"remote.origin.glab-resolved": "base", "remote.upstream.glab-resolved-base": "base:x/y"}, []),
        ("a gitlab head choice", {"origin": gitlab, "upstream": "https://gitlab.com/a/b/c.git"}, {"remote.upstream.glab-resolved": "head:x/y"}, []),
        ("a local path", {"origin": "/srv/git/repo.git"}, {}, []),
        ("a short path", {"origin": "https://github.com/repo"}, {}, []),
        ("enterprise github", {"origin": enterprise}, {}, [token, no_token]),
        ("enterprise gitlab", {"origin": enterprise}, {}, [no_token, token]),
        ("enterprise both", {"origin": enterprise}, {}, [token, token]),
        ("enterprise neither", {"origin": enterprise}, {}, [no_token, no_token]),
        ("enterprise with a port", {"origin": "https://code.example.com:8443/team/app"}, {}, [no_token, token]),
    ]  # fmt: skip
    for name, remotes, config, claims in layouts:
        for given in ("#15", "!15"):
            for forge in ("github", "gitlab"):
                replies = [*claims, fixture(f"{forge}/resolve"), fixture(f"{forge}/poll")]
                yield one(f"{given} in {name}, {forge} answering", [*RUN, given], replies, remotes=remotes, git_config=config)
    yield one("#15 outside a checkout", [*RUN, "#15"])


def paced_scenarios() -> Iterator[Scenario]:
    """Runs that wait, which take real seconds."""
    resolve, poll, red = fixture("github/resolve"), fixture("github/poll"), fixture("github/poll_red")
    limited, unavailable = fixture("github/poll_rate_limited"), fixture("github/poll_unavailable")
    soon = Reply(b"HTTP/2.0 429 Slow\r\nRetry-After: 1\r\n\r\n{}", 1)
    waits = ["--snapshot", SNAPSHOT, "--interval", "1s", "--timeout"]
    yield one("an event on a later poll", [*waits, "8s", GITHUB_PR], [resolve, poll, poll, red])
    yield one("a condition on a later poll", [*waits, "8s", "--until", "colour=red", GITHUB_PR], [resolve, poll, red])
    yield one("a timeout", [*waits, "2s", GITHUB_PR], [resolve, poll, poll, poll, poll])
    yield one("a retry", [*waits, "8s", GITHUB_PR], [resolve, poll, unavailable, red])
    yield one("a short rate limit", [*waits, "8s", GITHUB_PR], [soon, resolve, poll, soon, red])
    yield one("a long rate limit", [*waits, "3s", GITHUB_PR], [resolve, limited])
    yield one("a rate limit naming no wait", [*waits, "3s", GITHUB_PR], [resolve, Reply(b"HTTP/2.0 429 Slow\r\n\r\n{}", 1)])
    yield one("giving up", [*waits, "20s", GITHUB_PR], [resolve, *[unavailable] * 10])
    yield one("a call past the deadline", [*waits, "2s", GITHUB_PR], [resolve, fixture("github/poll", delay=4)])
    yield one("a locate past the deadline", [*waits, "1s", "#1"], [Reply(b"t", delay=3)], remotes={"origin": "https://code.example.com/o/r"})


# --- Running -------------------------------------------------------------------------------------


@dataclass
class Observed:
    code: int
    stdout: str
    stderr: str
    calls: str
    files: dict[str, str]


ISO_TIME = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ")
SINCE = re.compile(r'("since": )(\d+)')
DECODE_REASON = re.compile(r'((?:unreadable reply from \w+|is not a babysit snapshot file): )(?!version \d)[^\n]*?(",?)?$', re.MULTILINE)
CLOSE_SECONDS = 3_600
ROUND_SECONDS = 10
HUNG = -1


def normalised(text: str, started: float, held: set[str]) -> str:
    """The text with times near now as offsets, except a `since` that was `held` before the run, and
    without the reason a JSON decoder gives."""

    def offset(seconds: float, otherwise: str) -> str:
        delta = seconds - started
        return f"<now+{round(delta / ROUND_SECONDS) * ROUND_SECONDS}s>" if abs(delta) < CLOSE_SECONDS else otherwise

    text = ISO_TIME.sub(lambda m: offset(calendar.timegm(time.strptime(m[0], "%Y-%m-%dT%H:%M:%SZ")), m[0]), text)
    text = SINCE.sub(lambda m: m[0] if m[2] in held else m[1] + offset(int(m[2]), m[2]), text)
    return DECODE_REASON.sub(lambda m: f"{m[1]}<reason>{m[2] or ''}", text)


def run_step(binary: Path, fakes: Fakes, step: Step, work: Path) -> Observed:
    work.mkdir(exist_ok=True)
    fakes.load(step.replies)
    before = work / SNAPSHOT
    held = {found[2] for found in SINCE.finditer(before.read_text())} if before.is_file() else set()
    started = time.time()
    reader, writer = os.pipe()
    os.close(reader)
    stdout = writer if step.unread else subprocess.PIPE
    try:
        done = subprocess.run(
            [binary, *step.args], stdout=stdout, stderr=subprocess.PIPE, cwd=work, env=fakes.env, timeout=STEP_LIMIT_SECONDS
        )
    except subprocess.TimeoutExpired:
        return Observed(HUNG, "", "", fakes.calls(), {})
    finally:
        os.close(writer)
    files = {
        str(path.relative_to(work)): normalised(path.read_text(errors="surrogateescape"), started, held)
        for path in sorted(work.rglob("*"))
        if path.is_file() and os.access(path, os.R_OK) and ".git" not in path.parts
    }
    return Observed(
        done.returncode,
        normalised((done.stdout or b"").decode(errors="surrogateescape"), started, held),
        normalised(done.stderr.decode(errors="surrogateescape"), started, held),
        fakes.calls(),
        files,
    )


def prepare(scenario: Scenario, work: Path, env: dict[str, str]) -> None:
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir()
    for name, text in scenario.files.items():
        (work / name).write_text(text)
    for name in scenario.directories:
        (work / name).mkdir()
    for name, mode in scenario.modes.items():
        (work / name).chmod(mode)
    for name, to in scenario.links.items():
        (work / name).symlink_to(to)
    if scenario.remotes is None:
        return
    git = ["git", "-C", work]
    subprocess.run([*git, "init", "-q"], check=True, env=env)
    for name, url in scenario.remotes.items():
        subprocess.run([*git, "remote", "add", name, url], check=True, env=env)
    for key, value in scenario.git_config.items():
        subprocess.run([*git, "config", key, value], check=True, env=env)


def observe(binary: Path, fakes: Fakes, scenario: Scenario) -> list[Observed]:
    work = fakes.root / "work"
    prepare(scenario, work, fakes.env)
    if not scenario.locked:
        return [run_step(binary, fakes, step, work) for step in scenario.steps]
    with open(work / f"{SNAPSHOT}.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        return [run_step(binary, fakes, step, work) for step in scenario.steps]


def where_they_part(rust: str, blood: str) -> str:
    at = next((at for at, (a, b) in enumerate(zip(rust, blood)) if a != b), min(len(rust), len(blood)))
    window = slice(max(at - SHOWN_BEFORE, 0), at + SHOWN_AFTER)
    return f"    rust:  {rust[window]!r}\n    blood: {blood[window]!r}"


def differences(rust: list[Observed], blood: list[Observed]) -> list[str]:
    found = []
    for number, (expected, actual) in enumerate(zip(rust, blood, strict=True), start=1):
        if expected.code == HUNG:
            found.append(f"  step {number} hung")
        for what in ("code", "stdout", "stderr", "calls", "files"):
            want, got = getattr(expected, what), getattr(actual, what)
            if want != got:
                found.append(f"  step {number} {what}\n{where_they_part(str(want), str(got))}")
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust", type=Path)
    parser.add_argument("blood", type=Path)
    parser.add_argument("group", nargs="*", help="compare only these groups of scenarios")
    parser.add_argument("-k", metavar="TEXT", default="", help="compare only the scenarios whose name contains this")
    given = parser.parse_args()
    rust, blood = given.rust.resolve(), given.blood.resolve()
    with tempfile.TemporaryDirectory() as root:
        baselines = Baselines(rust, Fakes(Path(root) / "seeds"))
        groups = {
            "waits": paced_scenarios(),
            "arguments": argument_scenarios(),
            "polls": poll_scenarios(baselines),
            "rules": flag_scenarios(baselines),
            "replies": mutation_scenarios(baselines),
            "snapshots": snapshot_scenarios(baselines),
            "files": file_scenarios(),
            "targets": target_scenarios(),
            "failures": failure_scenarios(),
            "checkouts": checkout_scenarios(),
        }
        local = threading.local()

        def compare(scenario: Scenario) -> list[str]:
            if not hasattr(local, "fakes"):
                local.fakes = Fakes(Path(root) / f"worker-{threading.get_ident()}")
            return differences(observe(rust, local.fakes, scenario), observe(blood, local.fakes, scenario))

        chosen = {
            group: [scenario for scenario in scenarios if given.k in scenario.name]
            for group, scenarios in groups.items()
            if not given.group or group in given.group
        }
        failed = 0
        with ThreadPoolExecutor(WORKERS) as pool:
            compared = {
                group: [(scenario.name, pool.submit(compare, scenario)) for scenario in scenarios]
                for group, scenarios in chosen.items()
            }
            for group, results in compared.items():
                differing = [(name, found.result()) for name, found in results if found.result()]
                failed += len(differing)
                print(f"{group}: {len(results) - len(differing)} of {len(results)} match", flush=True)
                for name, found in differing[:SHOWN_DIFFERENCES]:
                    print(f"\n{name}", *found, sep="\n")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
