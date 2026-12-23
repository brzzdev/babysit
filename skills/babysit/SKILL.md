---
name: babysit
description: Wait on a GitHub pull request, GitLab merge request, issue, GitLab job or pipeline, or Slack thread with the `babysit` CLI, which blocks until CI settles; a review, thread, comment, or Slack reply lands; or the target merges, closes, or finishes. Use whenever you must wait for something to happen on a PR, MR, issue, or Slack thread, or a GitLab job or pipeline such as one you retried or played, in place of `gh pr checks --watch`, `glab ci status --live`, or a polling loop, or when the `babysit` command comes up.
metadata:
  author: Paul Breeze
---

# Waiting with `babysit`

Checked against babysit 0.6.1. Run `babysit --version` first; the caller's contract,
[`docs/usage.md`](https://github.com/brzzdev/babysit/blob/main/docs/usage.md), is the authority
when something here doesn't match.

```sh
babysit --snapshot <PATH> --brief [--on RULE]... [--ignore RULE]... [--until CONDITION]... [--out FILE] [--timeout DURATION] TARGET...
```

Pass `--brief`, since bot reviews run to thousands of characters, mostly hidden HTML comments: it
prints each `body` without HTML comments, its whitespace collapsed, and cut to 200 characters, and
marks one that lost an HTML comment or was cut `"truncated": true`. `body^=` still matches the forge's full text, which stays
at the event's `url`; read it there when the cut part matters.

A target is a web URL, a Slack thread's permalink (a reply's keeps its `?thread_ts=…&cid=…`), or
inside a checkout `#<n>` (a GitHub PR or issue, a GitLab issue) or `!<n>` (a GitLab MR). Several
targets can share one run.

A Slack permalink watches one thread. If you're waiting for an answer in a DM, tell the user
to check the DM too. A new top-level message won't wake the watch.

A Slack thread needs `curl` 8.3 or later and a Slack user token (`xoxp-`) with the
`channels:history`, `groups:history`, `im:history`, and `mpim:history` scopes, exported as
`BABYSIT_SLACK_TOKEN`. Include the Slack target even if the variable is unset in your shell.
A shell function wrapping `babysit` may load it as the run starts.

**Give each PR one watcher.** With two, one event wakes you twice. Where the harness has a PR watch
of its own, such as T3 Code's `watch_pull_request`, use that when the user only wants telling that a
PR's CI passed and no babysit run watches the PR already. Use babysit for every other wait, even
where the harness's instructions send babysitting to its watch: that watch can miss comments from
the account you share with the user, which a review loop needs. When babysit takes a PR over, start
its run, end the harness's watch (`unwatch_pull_request`), then read the comments and reviews
already on the PR, since they won't wake you.

## The loop

Resuming a loop whose last run never reported its exit? [Recover the lost run](#a-lost-run) first.

1. **Pick a snapshot file.** It is the loop's memory between runs. Keep it inside the git dir, where
   it is never committed and each worktree gets its own:
   ```sh
   snap="$(git rev-parse --git-path babysit-pr-42.json)"
   ```
   Its directory must already exist, or the run fails with `snapshot_io`. Give each loop its own
   file: events a run's rules ignore still count as seen, so a file shared by loops with different
   rules loses events, and one file allows one run at a time (`lock_held`).
2. **Take stock**, except in an `--until` wait such as the CI-only set below: skip to step 3,
   since a condition sees what is already true (see [Conditions](#conditions)). The first poll of
   a target only records its **baseline**: red CI or an open thread that is already there never
   wakes. Run once with `--timeout 0`, which polls each target once and exits 3 (on a resumed
   snapshot it can wake instead: act on its events too), and read `targets[]`: `state`, `colour`
   (`null` while CI is unsettled), `merge`, and `unresolved_threads`. Each red or amber `colour`,
   `conflicted` `merge`, and nonzero `unresolved_threads` it shows is yours to deal with: none of
   them will wake you.
3. **Wait.** Start the run as a background job, as step 2's command if you ran it, with the
   `--timeout` below and `--out` naming a file of its own (see
   [Acting on a wake](#acting-on-a-wake)), before you deal with anything step 2 showed, so anything
   landing meanwhile wakes it. It runs until a wake, `met`, an error, or its `--timeout`; `met` ends
   an `--until` wait, so go to step 6:
   - **Claude Code**: `run_in_background`. The harness re-invokes you when it exits and reports
     babysit's exit status.
   - **Codex**: the command keeps running in its session but nothing re-invokes you, so poll it
     with an empty `write_stdin` until it exits; each poll returns within
     `background_terminal_max_timeout`, 5 minutes by default, with the job still running.
     `codex exec` kills it when the turn ends, so keep polling within the turn.

   If you end your turn while the job runs, and the harness offers a tool that keeps the session
   marked as working until a background task finishes, such as T3 Code's `t3_background_wait`,
   register the job with it. When the turn leaves the user something to act on now, such as a
   mergeable MR, a decision only they can make, or a step only they can take, add
   `needsUserAction: true`, which tells them the thread needs them, and register the job again
   without it once they've acted. If the tool has no such option, leave every job unregistered for as
   long as that holds, since only an idle thread notifies them, and clear one registered earlier by
   passing its task ID with `waiting: false`.
   - Call it after the launch's result arrives, with the task ID that result printed. It takes
     background command IDs only: a subagent keeps the session working on its own.
   - When it refuses the ID as not running, call it once more after your next tool call, since the
     harness can learn of a launch seconds late. A job that has already exited needs no
     registration: its exit notice re-invokes you for step 4. If the tool refuses a second time,
     tell the user the thread may show idle until the job exits.

   **A harness may cap a background job**, stopping it with no envelope. A stopped run saves
   nothing past its first baselines, so end the run first: give babysit a `--timeout` 5 minutes
   under the shortest cap below, in one unit as babysit's durations take it, such as `115m` under
   2 hours. Where none applies, as on Codex, drop the `--timeout`.
   - **Claude Code** caps it when the Bash tool's description gives a background command a time
     limit, as in unattended sessions (`-p`, the Agent SDK, CI, cloud); terminal, desktop app, and
     VS Code sessions have none
     ([Time limit for background commands](https://code.claude.com/docs/en/tools-reference#time-limit-for-background-commands)).
     Pass the Bash call's `timeout` at the maximum that description states, 2 hours unless
     `BASH_MAX_TIMEOUT_MS` raises it: left out, it defaults to 30 minutes.

   When you also wait on a condition babysit can't wake on, give the shorter of that condition's
   `--timeout` and the cap's, since babysit takes one, and recheck the condition on every exit.

4. **Act on the exit status** and, on a wake, on every event in `events` (both below).
5. **Run the identical command again**, with step 3's Bash `timeout`, registering it or leaving it
   unregistered as step 3 says, since a restart is a new task. The baseline carries over, so only
   what happened since the last wake can wake the next run. A run that timed out under a cap, or
   that the harness stopped at one, is neither a wake nor a stop: start it again at once, whatever
   the stop's notice says. Stop when a run wakes on `state.merged` or `state.closed`, or
   `targets[].state` reads `merged` or `closed`, when the goal you were waiting for is reached, or
   on an error you can't fix.
6. **Forget the snapshot file** when step 5 stops on a merge, a close, or your goal. Keep it after
   an error, so a resumed loop picks up where it left off:
   ```sh
   babysit forget --snapshot "$snap"
   ```
   Run it whether or not the file exists: it exits 0 either way. `lock_held` means a run still
   holds the file: stop it if it's your own background run, wait for it to exit, and forget again;
   otherwise leave the file.

### A lost run

Restarting the harness can end a run, or cut it off from you, without waking you. With `snap` set as
in step 1, find it with `lsof -a -c babysit -t "$snap.lock"`, which prints the process holding the
snapshot, and follow its parent processes. If they include the nearest `claude` or `codex` process
above your own shell, the run is live, so leave it. If they lead to another session or a terminal, it
may be someone else's, so tell the user. Otherwise it can't wake you: stop it and wait for it to
exit.

Once no process holds the snapshot, look for the run's `--out` file, which the next run deletes. An
envelope there is the lost exit, so go to step 4, unless its `error.kind` is `lock_held`. Otherwise
run the identical command again, as in step 5.

## Exit status

| Exit | `outcome`   | Do                                                                                                                                       |
| ---- | ----------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| 0    | `woke`      | Act on `events`, then re-run                                                                                                             |
| 0    | `met`       | Every target meets an `--until`. Read `targets[]` for the state that met it, and carry on                                                |
| 1    | `error`     | Read `error.kind` (below). Exit 1 with `outcome: "woke"` means the save failed after printing: act on the events, and expect them again  |
| 2    | none        | A usage error: no envelope on stdout, the reason on stderr. Fix the command                                                              |
| 3    | `timed_out` | No wake, and no `--until` met, before `--timeout`: step 2's usual exit; otherwise recheck any condition the timeout was for, then step 5 |

| `error.kind`       | Do                                                                                                                                                                                         |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `auth`             | If `error.forge` is `slack`, see [Slack authentication](#slack-authentication). Otherwise report the sign-in failure, refusal, or conflicting `gh` and `glab` tokens for the host          |
| `cli_missing`      | Tell the user which of `gh`, `glab`, `git`, or `curl` is missing, or that `curl` is older than 8.3                                                                                         |
| `condition_unfit`  | Every condition tests a field the target doesn't carry: `colour` on an issue or Slack thread, or `absent_ci`, `merge`, or `unresolved_threads` on anything but a PR or MR. Fix the command |
| `lock_held`        | Another run owns this snapshot file. If you lost it, [recover it](#a-lost-run). Otherwise wait for it, or use another file; the `.lock` file stays, so leave it                            |
| `poll_failed`      | The forge failed 10 calls in a row, once under `--timeout 0`, or once on Slack's `invalid_arguments`. Report it before starting another run                                                |
| `snapshot_io`      | The snapshot file or its directory can't be read or written                                                                                                                                |
| `target_not_found` | The target is wrong, gone, or not visible to the CLI's account                                                                                                                             |

### Slack authentication

Read `error.message` for the reason.

- `BABYSIT_SLACK_TOKEN is not set` — ask the user to configure the token.
- `missing_scope` — the token lacks a permission. If you can run `auth.test` with the same token
  from your environment, compare its `x-oauth-scopes` response header with the four scopes above
  and name the missing ones. If you can't verify them, ask the user to check all four. Have them
  add the missing scopes under **OAuth & Permissions → User Token Scopes**, reinstall the app,
  and update the stored token if it changed.
- For any other refusal, report Slack's reason to the user.

## Rules

A rule is one quoted argument: an optional kind pattern (`ci.settled`, or a whole noun like
`thread.*`), then `field=value` terms that must all hold. Commas are alternatives within a term,
and a double-quoted value keeps its spaces and commas, with `\"` and `\\` for a literal quote and backslash.
Repeated `--on` rules are ORed, and `--ignore` beats `--on`. With no `--on`, every event wakes,
including your own pushes.

| Field     | Carried by                                                         | Values                                                           |
| --------- | ------------------------------------------------------------------ | ---------------------------------------------------------------- |
| `actor`   | most kinds                                                         | a login (`name[bot]` for a GitHub app), `@bot`, `@human`, `@me`  |
| `body`    | `comment.*`, `review.submitted`, `thread.opened`, `thread.replied` | `body^=<prefix>` only: the body starts with it, case-sensitively |
| `colour`  | `ci.finished`, `ci.settled`                                        | `amber`, `green`, `red`                                          |
| `state`   | `review.submitted`                                                 | `approved`, `changes_requested`, `commented`                     |
| `subject` | `review.withdrawn`                                                 | an account selector, as for `actor`                              |

Starting sets:

```sh
# A PR or MR until it lands
--on 'ci.*' --on 'comment.*' --on 'merge.conflicted' --on 'review.*' --on 'state.*' \
  --on 'thread.*' --ignore 'comment.* actor=@me' --ignore 'thread.* actor=@me'

# Only until CI settles or proves absent, to carry on with work that needs it green: one run.
# `state=closed,merged` ends it on a PR already closed, whose CI may never settle
--until 'colour=green,red,amber' --until 'absent_ci=true' --until 'state=closed,merged' \
  --on 'state.*'

# A GitLab job until it finishes. Start it after `glab ci retry` or `glab ci play`, not before: an
# unplayed manual job is already amber
--until 'colour=green,red,amber'

# One GitLab pipeline until it finishes or needs someone: stop on `met` or a `ci.finished` wake.
# Check its status before each run, as "What bites" says
--until 'state=closed' --until 'colour=amber' --on 'ci.finished' --timeout 30m

# A reply on an issue
--on 'comment.* actor=@human' --on 'state.*' --ignore 'comment.* actor=@me'

# A reply in a Slack thread
--on 'comment.*' --ignore 'comment.* actor=@me'
```

What bites:

- **A missing field never matches.** `ci.*`, `head.pushed`, `merge.*`, and `thread.unresolved`
  carry no actor, so `--ignore 'actor=@me'` never drops them, and `actor=@human` never matches them. An account whose
  bot flag the forge doesn't report matches neither `@bot` nor `@human`. `ci.absent` carries no
  `colour`, so `ci.* colour=red` never matches it.
- **`@me` is whoever `gh` or `glab` is signed in as.** When you post through the user's CLI, that is
  the user too, so ignoring `@me` also hides their own comments, and on `state.*` it hides the merge
  or close they make. Scope it to `comment.*` and `thread.*`, and drop it when they review through
  the same account. Where another agent posts from that account too, ignoring `@me` hides its posts
  as well, so add the prefix your own posts start with:
  `--ignore "thread.* actor=@me body^=\"Paul’s Claude:\""`.
- **Review bots post real findings in threads**, so `actor=@human` drops real work. Silence a noisy
  bot by login instead: `--ignore 'actor=gitar-bot[bot]'`.
- **CI settles only when it can.** A head with no checks never settles, and GitHub holds back green
  until every required check has reported, so wait on `ci.*`, whose `ci.absent` covers a head no
  check reports on, or pair `--until 'absent_ci=true'` with the colours.
- **Red settles on the first deciding failure**, even with other checks still pending, and a second
  failure wakes nothing. Once no check is pending, deciding or not, `ci.finished` wakes and lists
  every failure. If none was pending as CI turned red, `ci.settled` already listed them all and no
  `ci.finished` follows.
- **A pipeline needs a run of its own and a status check before each run**, a restart after a
  timeout included. Its `ci.finished` ends the run for every target. And when it is red and waits on
  a manual job, the run may never end: the pipeline stays `open`, and no `ci.finished` comes unless a
  poll saw it red with a job still pending. So read GitLab's status:
  `glab ci get --pipeline-id <id> --output json --jq .status`, adding `--repo <project URL>` outside
  the checkout. `manual` means nothing is running and someone must play a job, but hides any failure:
  run the recipe once with `--timeout 0` instead, tell the user about the manual job and whether
  `colour` is `red`, and go to step 6. If that run's `colour` is `null` or missing, check the status
  again instead. On any other status, start the run. After `glab ci retry` or `glab ci play`, wait
  10 seconds before the check, since GitLab can take a moment to update the status.
- **Nothing reports** a conflict clearing, or a job that isn't a deciding check finishing while
  other jobs decide, unless it was the last check pending on red CI. A GitLab `when: manual` job
  outside `rules:` is one: it defaults to `allow_failure: true`, while inside `rules:` it decides
  and holds CI amber.
- Issues report only `comment.*` and `state.*`; a pipeline only `ci.finished`, `ci.settled`, and
  `state.*`; a job only `ci.settled` and `state.*`; a Slack thread only `comment.*`, and its
  `targets[].state` stays `open`, so stop on your goal.
- **A retried job is a new job**, and its old URL stays failed: watch the URL `glab ci retry`
  prints. A played manual job keeps its URL, but reads amber until played, which meets
  `colour=…amber` on the first poll: start the wait after `glab ci play`. A bridge's own status
  follows its downstream pipeline only under `strategy: depend`; watch that pipeline by its URL
  instead.
- **On Slack, `@me` is the token's user** and a login is a Slack user id (`U…` or `W…`), or an
  integration's `bot_id`, which counts as `@bot`.

## Conditions

`--until` ends the run once every target's summary in `targets[]` passes one of its conditions,
the first poll included, so a state that already holds ends the run at once with `met`. A
condition is a rule with no kind pattern: `field=value` terms that must all hold, commas as
alternatives, repeated `--until` ORed. Its fields are the summary's: `state` (`closed`, `merged`,
`open`); on a PR, MR, job, or pipeline, `colour` (`amber`, `green`, `red`); and on a PR or MR
only, `absent_ci` (`false`, `true`), `merge` (`behind`, `clean`, `conflicted`), and
`unresolved_threads` (a number). A job or pipeline is `open` until it finishes, then `closed`.

- **With `--on`, whichever comes first ends the run**, and a round that does both ends `woke`.
- **With no `--on`, the run ends only on `met`, `--timeout`, or an error.**
- **`absent_ci` carries across runs** sharing the snapshot file: once `ci.absent` reported the
  head, it reads `true` whenever the PR or MR is open and no check reports on that head, until a
  push.

## Acting on a wake

stdout carries only the envelope; lines on stderr prefixed `babysit:` (retries, rate-limit waits)
are progress for humans. In the foreground, capture the envelope and the exit status apart, since
a pipe reports `jq`'s status instead:

```sh
out="$(babysit …)"; exit_code=$?
jq '.events[] | {kind, target, url, body, truncated, reply_to, path, line, colour, checks, warnings}' <<<"$out"
```

In the background, the harness's output file mixes the envelope with stderr and its own lines, so
pass `--out` with a file only this run writes, such as `"$snap.wait.json"`, never the snapshot
file, and read it with the `jq` filter above, naming the file in place of `<<<"$out"`. stdout stays empty, the harness reports the exit status, and
the file holds one whole envelope once the run ends. babysit deletes an earlier run's file once it
holds the snapshot's lock, so no file means the run ended without an envelope: killed, or failing
to write it (exit 1). After exit 2, read stderr, not the file.

Run the forge commands below from the target's checkout: `{owner}`, `{repo}`, and `:fullpath`
resolve from the current directory's repo. Elsewhere, take the host from the target's URL: for
`gh`, set `GH_HOST=<host>` and `GH_REPO=<host>/<owner>/<repo>`; for `glab api`, pass
`--hostname <host>` and put the URL-encoded project path in place of `:fullpath`.

- **Red or amber CI:** `checks` lists the deciding checks that failed or wait; `warnings` lists
  failed checks that don't decide. A check's `job_id` reaches its log: `gh run view --job <job_id>
  --log-failed`, or `glab ci trace <job_id>`, adding `--repo <project URL>` outside the checkout.
  A GitLab `pipeline` check whose `conclusion` is `retargeted` means GitLab retargeted the MR and
  wants a new pipeline: `glab api -X POST 'projects/:fullpath/merge_requests/<iid>/pipelines'`.
  A GitHub check with `conclusion` `action_required`, no `job_id`, and a workflow run page
  (`…/actions/runs/<id>`) as its `url` is a held workflow, waiting on a maintainer's approval
  there. Tell the user and leave the approval to them, since it runs code from outside the repo.
- **To fix every failure in one push**, wait with rules that cover `ci.settled` and `ci.finished`,
  since an `--until` on `colour` ends at the first failure. After a red `ci.settled`, stay on the
  same snapshot file: a new one takes red CI that has since finished as its baseline and never
  wakes. Ask the forge whether a check is still queued or running, with
  `gh pr checks <n> --json name,state` or the pipeline's `status` in
  `glab ci get --merge-request=<iid>`. One waiting on someone doesn't count, though `gh`'s `bucket`
  calls it `pending`.
  - **If one is**, go on to step 5, fix what you have meanwhile, and push once `ci.finished` lists
    the rest.
  - **If none is**, run step 5's command once with `--timeout 0`. It wakes with `ci.finished` if
    anything finished after `ci.settled`; otherwise `ci.settled` listed every failure.
- **`ci.absent`** means no check has reported on `head_sha` in the `minutes` since babysit first
  saw it: the repo, or the paths this head changes, may run no CI. Tell the user, and stop
  waiting for green unless they expect CI; if you keep watching, a check that reports later still
  wakes `ci.settled`.
- **Answer a thread** with its `reply_to`, which is the first comment's id on GitHub and the
  discussion id on GitLab:
  ```sh
  gh api 'repos/{owner}/{repo}/pulls/<n>/comments/<reply_to>/replies' -f body='…'
  glab api 'projects/:fullpath/merge_requests/<iid>/discussions/<reply_to>/notes' -f body='…'
  glab api 'projects/:fullpath/issues/<iid>/discussions/<reply_to>/notes' -f body='…'
  ```
  A GitHub `comment.created` stands outside any thread: answer it with `gh pr comment <n>` or
  `gh issue comment <n>`. A Slack event's `reply_to` is the parent's `ts`: reply in the thread
  through `chat.postMessage` with it as `thread_ts`.
- **`merge.conflicted`** means the head conflicts with its base. **`merge.behind`** means the forge
  wants the head updated before merging; ask before rebasing for it. A GitLab project that rebases
  at merge time never reports it, since GitLab rebases the head itself.
- Each event's `url` links it on the web, for the line you report to the user.
