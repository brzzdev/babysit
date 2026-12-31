# Results

**The two are close at run time.** Built for size, as babysit ships, both start in the same time and use
the same CPU time on an ordinary poll, within noise. On a very large one, the port uses about a fifth
less CPU time and peaks about 8% higher in memory. It finishes a poll much sooner, but nearly all of that,
and much of the CPU saving, comes from [one constant in the Rust version](#why-the-wall-clock-differs),
not from the language. The port's binary is about a tenth smaller. The clearest gain is build time: a cold
release build takes 6.4 s against 14.8 s, and a cold typecheck 0.8 s against 3.5 s.

None of this would be felt in use. babysit waits 30 seconds between polls by default, and one real
`gh api graphql` call took about 430 ms here, the median of 7, which is more than any poll below.

## How it was measured

Measured on 31 December 2026 on an Apple M4 Max with 14 cores and 36 GB of memory, running macOS
27.3.1, with Rust 1.100.0 and Blood 0.0.28. The machine was in ordinary use, with a load average of
about 15, so the fastest run is given beside the median, and differences of a few per cent are noise.

- **Size** is how babysit ships: `opt-level = "z"` for Rust and `--opt z` for Blood.
- **Speed** is `opt-level = 3` and `--opt 3`.
- All four use full link-time optimisation. Blood keeps its integer overflow checks on in release
  builds, and Rust's release profile leaves them off.
- `gh` is a small C program that replays recorded replies, so no time goes on the network. Its own cost
  is the last row of each table, and is included in every other row.
- Each build runs in turn, and all must save the same snapshot.

`just bench` reproduces the sizes and run times, and `just bench-builds` the build times.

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
| Rust, size | 1.1 ms | 1.0 ms | 1.5 ms | 1.4 ms | 2.1 MB |
| Rust, speed | 1.1 ms | 1.0 ms | 1.5 ms | 1.3 ms | 2.1 MB |
| Blood, size | 1.1 ms | 1.0 ms | 1.5 ms | 1.3 ms | 2.0 MB |
| Blood, speed | 1.1 ms | 1.0 ms | 1.5 ms | 1.3 ms | 2.0 MB |

### Poll one pull request

60 runs of each, 2 CLI calls a run, 0.0 MB of replies.

| Build | CPU, median | CPU, fastest | Wall clock, median | Wall clock, fastest | Peak memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Rust, size | 4.4 ms | 3.8 ms | 34.6 ms | 29.9 ms | 2.6 MB |
| Rust, speed | 4.5 ms | 4.1 ms | 35.7 ms | 29.8 ms | 2.9 MB |
| Blood, size | 4.2 ms | 3.7 ms | 9.0 ms | 8.7 ms | 2.5 MB |
| Blood, speed | 4.0 ms | 3.6 ms | 8.9 ms | 7.8 ms | 3.3 MB |
| The CLI calls alone | 2.0 ms | 1.7 ms | 2.8 ms | 2.4 ms | 1.6 MB |

### Poll one with 2,000 comments

20 runs of each, 21 CLI calls a run, 2.8 MB of replies.

| Build | CPU, median | CPU, fastest | Wall clock, median | Wall clock, fastest | Peak memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Rust, size | 57.2 ms | 53.7 ms | 323.9 ms | 304.1 ms | 26.0 MB |
| Rust, speed | 45.5 ms | 41.7 ms | 314.1 ms | 289.1 ms | 26.4 MB |
| Blood, size | 45.6 ms | 41.9 ms | 57.7 ms | 51.5 ms | 28.1 MB |
| Blood, speed | 38.7 ms | 36.6 ms | 50.5 ms | 46.8 ms | 28.9 MB |
| The CLI calls alone | 17.3 ms | 15.8 ms | 25.6 ms | 22.8 ms | 1.6 MB |

### Build time

The median of 3 builds. A cold build includes the Rust version's dependencies, which are downloaded
beforehand; the port has only Blood's standard library. The edit changes one message in `run`.

| Command | Cold | After an edit |
| --- | ---: | ---: |
| `cargo check --locked` | 3.5 s (7.8 s CPU) | 0.2 s (0.2 s CPU) |
| `cargo build --release --locked` | 14.8 s (20.7 s CPU) | 12.9 s (12.0 s CPU) |
| `blood check` | 0.8 s (2.4 s CPU) | 0.0 s (0.0 s CPU) |
| `blood build --release --opt z --lto full -o babysit` | 6.4 s (13.5 s CPU) | 6.8 s (4.9 s CPU) |
| `blood build --release -o babysit` | 2.7 s (14.6 s CPU) | 0.7 s (1.4 s CPU) |

## Why the wall clock differs

Rust's `exec.rs` checks every 10 ms whether a CLI call has finished, which adds about 12 ms to each call.
The port waits for the exit itself. To see what that costs, `WAIT_STEP` was set to 1 ms by hand in a copy
of the Rust version, built for size and run in turn with the others. It closes most of the gap:

| Build | One pull request, wall clock | 2,000 comments, wall clock | 2,000 comments, CPU |
| --- | ---: | ---: | ---: |
| Rust | 34.6 ms | 323.9 ms | 57.2 ms |
| Rust, checking every 1 ms | 9.9 ms | 68.8 ms | 50.1 ms |
| Blood | 9.0 ms | 57.7 ms | 45.6 ms |

These are medians. A copy with the constant changed is needed to repeat them, so `just bench` leaves
them out.

## Size of the source

Leaving out tests, comments, blank lines, GraphQL queries, and help text, the Rust version is about
6,000 lines and the port about 5,300.
