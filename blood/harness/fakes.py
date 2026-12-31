"""Runs a babysit binary against fake `gh`, `glab`, and `curl` programs that replay recorded replies."""

import json
import re
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path

HARNESS = Path(__file__).resolve().parent
REPO = HARNESS.parent.parent
FIXTURES = REPO / "src"
CLIS = {"github": "gh", "gitlab": "glab", "slack": "curl"}
ERROR_STATUS = 400


@dataclass(frozen=True)
class Reply:
    out: bytes
    code: int = 0
    delay: int = 0
    err: str = ""
    orphaned: bool = False
    """Whether a child left running writes it, after the CLI has exited."""


@dataclass
class Fakes:
    """A directory of fake CLIs, and the environment that puts them first on `PATH`."""

    root: Path

    def __post_init__(self) -> None:
        self.bin = self.root / "bin"
        self.replies = self.root / "replies"
        self.bin.mkdir(parents=True)
        fake = self.root / "fake_cli"
        subprocess.run(["cc", "-O2", "-Wall", "-Werror", "-o", fake, HARNESS / "fake_cli.c"], check=True)
        for cli in CLIS.values():
            shutil.copy(fake, self.bin / cli)
        (self.bin / "git").symlink_to(shutil.which("git"))

    @property
    def env(self) -> dict[str, str]:
        return {
            "BABYSIT_SLACK_TOKEN": "xoxp-fake",
            "FAKE_REPLIES": str(self.replies),
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "HOME": str(self.root),
            "PATH": str(self.bin),
        }

    def load(self, replies: list[Reply]) -> None:
        shutil.rmtree(self.replies, ignore_errors=True)
        self.replies.mkdir()
        for number, reply in enumerate(replies, start=1):
            (self.replies / f"{number}.out").write_bytes(reply.out)
            if reply.code:
                (self.replies / f"{number}.code").write_text(str(reply.code))
            if reply.delay:
                (self.replies / f"{number}.delay").write_text(str(reply.delay))
            if reply.err:
                (self.replies / f"{number}.err").write_text(reply.err)
            if reply.orphaned:
                (self.replies / f"{number}.orphaned").touch()

    def rewind(self) -> None:
        """Answers the next call with the first reply again."""
        for name in ("calls", "count"):
            (self.replies / name).unlink(missing_ok=True)

    def calls(self) -> str:
        path = self.replies / "calls"
        return path.read_bytes().decode(errors="surrogateescape") if path.exists() else ""


def fixture(name: str, delay: int = 0) -> Reply:
    """The recorded reply `<forge>/<name>`, exiting as `gh api` and `glab api` do on an HTTP error."""
    forge, stem = name.split("/")
    out = (FIXTURES / forge / "fixtures" / f"{stem}.http").read_bytes()
    status = int(out.split(maxsplit=2)[1])
    if forge == "slack" or status < ERROR_STATUS:
        return Reply(out, delay=delay)
    return Reply(out, code=1, delay=delay, err=f"{CLIS[forge]}: recorded failure (HTTP {status})\n")


def opened(reply: Reply) -> tuple[bytes, dict]:
    """The reply's status line and headers, and its document."""
    head, body = reply.out.split(b"\r\n\r\n" if b"\r\n\r\n" in reply.out else b"\n\n", 1)
    return head, json.loads(body)


def sealed(head: bytes, document: object, code: int = 0, err: str = "") -> Reply:
    """The reply with `document` under `head`."""
    body = json.dumps(document, ensure_ascii=False, separators=(",", ":")).encode()
    return Reply(head + b"\r\n\r\n" + body, code, err=err)


def target_url(name: str) -> str:
    """The URL the recorded resolve reply `name` gives its target."""
    body = fixture(name).out.decode()
    found = re.search(r'"(?:html_url|web_url)":\s*"([^"]+/(?:pull|issues|merge_requests|work_items|pipelines)/\d+)"', body)
    assert found, f"{name} names no target"
    return found[1]
