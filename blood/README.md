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
| `just lint` | Typechecks and lints the port |

## How they are compared

[`harness/compare.py`](harness/compare.py) runs both binaries from the outside against fake `gh`,
`glab`, and `curl` programs that replay the replies recorded in `../src/*/fixtures`. Both must agree on
exit code, stdout, stderr, each call's arguments, and the bytes of every file left behind. The scenarios
cover arguments, every recorded poll after every other of its kind, rules and conditions, replies and
snapshot files with one field changed, locks and links, checkouts, rate limits, retries, and deadlines.

Two things are evened out first: times near now, and the reason a JSON decoder gives for refusing a
document.

## Known differences

- **Usage errors have no colour.** Rust's `clap` colours them on a terminal.
- **JSON errors are worded differently**, after `unreadable reply from …:` and
  `… is not a babysit snapshot file:`.
- **One usage line is shorter.** For a repeated flag that is also given a value, as in
  `--brief --brief=1`, `clap` lists every flag.
- **Some malformed JSON is refused that Rust's `serde` reads**: an array where an object belongs, a
  number for a `__typename`, and, in a snapshot file, a thread's `line` or `path` of the wrong type. No
  forge sends these, and babysit saves none of them.
- **A finished CLI call is noticed at once.** Rust checks every 10 ms.

The GraphQL queries and help text are copies, since Blood can't embed a file. `just compare` fails when
either falls behind the Rust version, as it does for the version number.
