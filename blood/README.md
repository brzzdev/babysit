# babysit in Blood

A port of babysit to [Blood](https://github.com/anomalyco/blood), a pre-alpha language that compiles
through Clang, to compare the two. The Rust version in [`../src`](../src) is the one that ships, and
the reference for this one: same flags, envelope, snapshot file, and exit codes, so the
[usage reference](../docs/usage.md) covers both.

[`RESULTS.md`](RESULTS.md) holds the benchmark.

## Running it

It needs Blood 0.0.28, Python 3.12 or later, `cc`, and [`just`](https://just.systems):

| Recipe | What it does |
| --- | --- |
| `just build` | Builds both versions for size, the port into `../target/blood/size` |
| `just compare` | Runs both through every scenario and prints where they differ |
| `just compare files waits` | Runs only the groups named |
| `just bench` | Benchmarks both, built for size and for speed |
| `just bench-builds` | Times cold and incremental builds |
| `just lint` | Typechecks and lints the port, with four advisories where a failure is dropped on purpose |

## How they are compared

[`harness/compare.py`](harness/compare.py) runs both binaries from the outside against fake `gh`,
`glab`, and `curl` programs that replay the replies recorded in `../src/*/fixtures`. Both must agree on
exit code, stdout, stderr, each call's arguments, and the bytes of every file left behind. The scenarios
cover arguments, every recorded poll after every other of its kind, rules and conditions, held workflows
and required checks, replies and snapshot files with one field changed, locks and links, checkouts, rate
limits, retries, and deadlines. None waits the minute it takes to see a rate limit's wait double.

Two things are evened out first: times near now, and the reason a JSON decoder gives for refusing a
document.

## Known differences

- **Help and usage errors have no colour.** Rust's `clap` styles them on a terminal.
- **Control characters in a usage error are kept.** Rust strips them when stderr isn't a terminal.
- **Help and usage always say `babysit`**, where Rust gives the name it was run under.
- **JSON errors are worded differently**, after `unreadable reply from …:` and
  `… is not a babysit snapshot file:`.
- **Some malformed JSON is read differently.** No forge sends any of it, and babysit saves none, so it
  takes a snapshot file damaged or edited by hand.
  - The port checks a whole document, where Rust's `serde` skips most unknown fields. So 128 levels of
    nesting in one, or, in a snapshot file, invalid UTF-8 or an unpaired surrogate, is refused.
  - The port refuses some values that `serde` reads: an array where an object belongs, a number for a
    `__typename`, and, in a snapshot file, a thread's `line` or `path` that is repeated or of the wrong
    type, and an enum's value spelled as an object.
  - The port reads some that Rust refuses: a number in an unknown field that overflows a double, and an
    unpaired surrogate in a forge's reply, as U+FFFD. `forget` also deletes a file that nests 126 levels
    deep.
- **Arguments must be UTF-8.** The port refuses any other as a usage error before it reads the rest, even
  after `--help`, where Rust passes a path on to the file system. With `CLICOLOR_FORCE` or
  `GH_FORCE_TTY` set, it also keeps environment variables that aren't UTF-8 from the CLIs it runs.
- **A deadline can pass late on a machine that slept.** A call's time limit stops counting during sleep,
  so one under way can run for up to 60 seconds after waking. Rust rechecks the clock every 10 ms.
- **A finished CLI call is noticed at once**, not at the next 10 ms check.

The GraphQL queries and help text are copies, since Blood can't embed a file. `just compare` fails when
either falls behind the Rust version, as it does for the version in `cli.blood`. The one in
`package.blood` is only a label.
