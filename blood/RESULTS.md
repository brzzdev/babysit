# Results

**The two are close at run time.** Built for size, as babysit ships, the port starts as fast and uses
less CPU time: 6% less on an ordinary poll, and 18% less on a very large one, where it also peaks 15%
higher in memory. It finishes a poll much sooner, but about nine-tenths of that comes from
[one constant in the Rust version](#why-the-wall-clock-differs), not from the language. The clearest
gain is build time: a cold release build takes 6.5 s against 15.2 s, and a cold typecheck 0.6 s against
3.7 s.

None of this would be felt in use. babysit waits 30 seconds between polls by default, and a real `gh` call
takes far longer than any figure here.

## How it was measured

Measured on 31 December 2026 on an Apple M4 Max with 14 cores and 36 GB of memory, running macOS
27.3.1, with Rust 1.100.0 and Blood 0.0.28. The machine was in ordinary use, with a load average of
about 20, so the fastest run is given beside the median, and differences of a few per cent are noise.

- **Size** is how babysit ships: `opt-level = "z"` for Rust and `--opt z` for Blood.
- **Speed** is `opt-level = 3` and `--opt 3`.
- All four use full link-time optimisation. Blood keeps its integer overflow checks on in release
  builds, and Rust's release profile leaves them off.
- `gh` is a small C program that replays recorded replies, so no time goes on the network. Its own cost
  is the last row of each table, and is included in every other row.
- Each build runs in turn, and all must save the same snapshot.

`just bench` reproduces the sizes and run times, and `just bench-builds` the build times.

ok: built babysit.main -> /Users/lckn/.t3/worktrees/babysit/t3-42fc7dae-94d0f6a17f8ff9a7/blood/../target/blood/size
ok: built babysit.main -> /Users/lckn/.t3/worktrees/babysit/t3-42fc7dae-94d0f6a17f8ff9a7/blood/../target/blood/speed
### Binary size

| Build | Size |
| --- | ---: |
| Rust, size | 922 KB |
| Rust, speed | 1,414 KB |
| Blood, size | 821 KB |
| Blood, speed | 1,726 KB |

### Start and print the version

60 runs of each, 0 CLI calls a run, 0.0 MB of replies.

| Build | CPU, median | CPU, fastest | Wall clock, median | Wall clock, fastest | Peak memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Rust, size | 1.4 ms | 1.0 ms | 1.8 ms | 1.4 ms | 2.1 MB |
| Rust, speed | 1.3 ms | 1.1 ms | 1.8 ms | 1.5 ms | 2.1 MB |
| Blood, size | 1.3 ms | 1.1 ms | 1.8 ms | 1.5 ms | 1.9 MB |
| Blood, speed | 1.3 ms | 1.1 ms | 1.8 ms | 1.5 ms | 2.0 MB |

### Poll one pull request

60 runs of each, 2 CLI calls a run, 0.0 MB of replies.

| Build | CPU, median | CPU, fastest | Wall clock, median | Wall clock, fastest | Peak memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Rust, size | 5.4 ms | 4.7 ms | 33.1 ms | 28.2 ms | 2.6 MB |
| Rust, speed | 5.6 ms | 5.0 ms | 33.5 ms | 28.7 ms | 3.0 MB |
| Blood, size | 5.1 ms | 4.2 ms | 11.0 ms | 8.8 ms | 2.5 MB |
| Blood, speed | 5.0 ms | 4.3 ms | 10.9 ms | 9.6 ms | 3.3 MB |
| The CLI calls alone | 2.5 ms | 2.0 ms | 3.6 ms | 2.8 ms | 1.6 MB |

### Poll one with 2,000 comments

20 runs of each, 21 CLI calls a run, 2.8 MB of replies.

| Build | CPU, median | CPU, fastest | Wall clock, median | Wall clock, fastest | Peak memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Rust, size | 72.4 ms | 65.9 ms | 299.4 ms | 293.5 ms | 25.0 MB |
| Rust, speed | 60.4 ms | 52.8 ms | 290.3 ms | 273.8 ms | 25.6 MB |
| Blood, size | 59.5 ms | 50.3 ms | 74.4 ms | 62.7 ms | 28.7 MB |
| Blood, speed | 54.8 ms | 44.9 ms | 68.2 ms | 58.3 ms | 29.4 MB |
| The CLI calls alone | 27.9 ms | 21.5 ms | 41.0 ms | 30.7 ms | 1.6 MB |

### Build time

The median of 3 builds. A cold build includes the Rust version's dependencies, which are downloaded
beforehand; the port has only Blood's standard library. The edit changes one message in `run`.

| Command | Cold | After an edit |
| --- | ---: | ---: |
| `cargo check --locked` | 3.7 s (8.0 s CPU) | 0.3 s (0.3 s CPU) |
| `cargo build --release --locked` | 15.2 s (21.9 s CPU) | 11.9 s (11.9 s CPU) |
| `blood check` | 0.6 s (2.4 s CPU) | 0.1 s (0.1 s CPU) |
| `blood build --release --opt z --lto full -o babysit` | 6.5 s (14.0 s CPU) | 6.1 s (5.0 s CPU) |
| `blood build --release -o babysit` | 3.2 s (15.4 s CPU) | 0.7 s (1.2 s CPU) |

## Why the wall clock differs

Rust's `exec.rs` checks every 10 ms whether a CLI call has finished, which adds about 11 ms to each call.
The port waits for the exit itself. Setting that `WAIT_STEP` to 1 ms in a copy of the Rust version, built
for size, closes most of the gap:

| Build | Poll one pull request | Poll one with 2,000 comments |
| --- | ---: | ---: |
| Rust | 31.3 ms | 294.2 ms |
| Rust, checking every 1 ms | 11.8 ms | 90.5 ms |
| Blood | 9.9 ms | 60.7 ms |

These are median wall clock times from a separate run, so they differ a little from the tables above.

## Size of the source

Leaving out tests, comments, blank lines, GraphQL queries, and help text, the Rust version is about
6,000 lines and the port about 5,300.
