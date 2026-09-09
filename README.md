# Active Work (`aw`)

`aw` is a small local cue board. It answers three questions:

- What am I working on?
- Where is each task now?
- What is the next action?

It is intentionally not a task tracker or an event log. Each task is one JSON
snapshot that gets replaced when its cue changes.

## Install

```bash
./install.sh
```

This installs the `aw` binary (`cargo install`) and symlinks the Claude Code /
Codex integrations (skills + hooks) from `integrations/` into place, so a
`git pull` here updates them everywhere. One manual step — registering the two
hooks — is documented in `integrations/README.md`. Binary only:

```bash
cargo install --path .
```

## Use

```bash
aw start \
  --project ClinicBase \
  --title "Fix invoice rounding" \
  --summary "Reproduced the bug" \
  --next "Inspect the calculator"

aw update CB-142 \
  --summary "Found the rounding point" \
  --next "Run invoice specs"

aw update CB-142 --state review --next "Review the diff"

aw

aw done CB-142 --summary "Verified and complete"

aw list --all

aw update CB-142 --detail "Moved rounding to the final total"   # work log bullet

aw time                  # active time per task, merged from heartbeats
aw time --month 2026-08  # one month only (local time)
```

## Backlog and kick-off

Work you want to do *later* is queued, not started, so it never crowds the
active board:

```bash
aw add --project ClinicBase --title "發票四捨五入"      # queue it
aw add --dir ~/code/landtop --title "Upgrade Rails"    # bind it to a worktree
aw add --title "..." --summary "..." --next "..."      # cues are optional

aw backlog                # the queue, grouped by project
aw remove AW-0031         # drop it — backlog items only
```

`aw add` picks the directory the work will happen in without requiring it to
exist yet: `--dir` wins, then the project's usual home (the directory most of
its tasks use, preferring one still on disk), then the current worktree. Queued
items are hidden from `aw`, `aw watch`, and `aw current`; `aw list --all` shows
them as `[backlog]`.

When you are ready to actually do one, hand it to an agent:

```bash
aw kick AW-0031                  # claude, in the task's directory
aw kick AW-0031 --worktree       # claude in its own worktree (claude only)
aw kick AW-0031 --agent codex    # codex exec, detached
aw kick AW-0031 --print          # show the command and prompt, launch nothing
aw kick AW-0031 -- --model opus  # anything after `--` goes to the agent's CLI
```

The agent wakes up with a briefing that names the task ID, so it writes cues to
`AW-0031` instead of starting a task of its own. The task flips to `working`
and records how it was launched: claude runs with `--bg` and a fresh session ID
(follow it with `claude attach <id>`), codex is detached into its own process
group with output appended to `$AW_HOME/runs/<ID>-<timestamp>.log`. The kicked
session is pinned to the same `AW_HOME` as the `aw kick` that launched it, so a
session started against one store can never write into another. A done task
refuses to be kicked, and a task whose directory has disappeared says so.

## Backup

`aw backup` turns `$AW_HOME` into a git repository on first run and commits
every change since the last snapshot; if a remote named `origin` exists it
pushes too. `./install.sh` registers a macOS LaunchAgent that runs it daily at
10:00 and 22:00 local time (log: `$AW_HOME/backup.log`). That twice-daily run
also closes any active task nobody has touched for more than 5 days, so the
board keeps showing work that is really in flight; backlog items are left
alone. To keep a copy off this machine, point it at a private repository once:

```bash
git -C ~/.agent-work remote add origin git@github.com:<you>/agent-work-backup.git
aw backup   # first push
```

Active time comes from heartbeats: the PostToolUse hooks (see
`integrations/`) run `aw ping` on every agent tool call, attributed to the
task the conversation is writing via its session ID. Heartbeats closer than
5 minutes merge into continuous work; larger gaps count as idle. Storage is
plain local files under `$AW_HOME/heartbeats/`.

## Live views

Two ways to keep the board on screen while agents work:

```bash
aw serve            # web board on http://127.0.0.1:7337 (--port to change)
aw watch            # terminal board, redrawn every 2s (--interval, --all)
```

`aw serve` binds localhost only and serves a single self-contained page that
polls every two seconds: tasks grouped by project, state-colored cards, the
next action, branch and dirty state, relative update times, and a "show done"
toggle. Cards flash briefly when their cue changes. A toggle switches the same
data into a kanban view — one column per state, backlog first — where you can
queue a new item and kick one off without leaving the browser.

The same server also serves a work diary at `/diary`, with daily, weekly, and
monthly views of what actually got done. Work-log bullets (`--detail`) are now
timestamped when they are written, so each one lands on the day it happened;
older untimed bullets show up on the day their task was last touched. The feed
behind the page is `/journal.json?month=YYYY-MM`.

Each day gets a one-line headline. Without a summary it is assembled from the
day's own bullets — the first outcome of its longest-running tasks, joined into
one sentence — so nothing is ever invented. `aw journal build` replaces that
with a written one:

```bash
aw journal build                     # this month (and yesterday's, just after midnight)
aw journal build --month 2026-08     # backfill one month
aw journal build --date 2026-09-08   # one day
aw journal build --force             # rewrite summaries that are already current
```

A summary is written per project, not per day: each one gets a headline of its
own, a `mark` (the phrase the page highlights, always a verbatim substring of
that headline), and up to three distilled bullets. The day-level headline is
derived by joining them. Bullets are outcomes, not the work log — the raw
`--detail` items stay in the JSON, behind the page's own toggle. The prompt
bans process talk outright: deploys, branches, merges, commits and test runs
may never be the subject of a sentence.

Summaries are cached one file per day in `$AW_HOME/journal/YYYY-MM-DD.json`,
fingerprinted against the material they describe and stamped with a schema
version: a day is summarized once and skipped forever after, unless its bullets
change or `aw` starts speaking a newer cache format — which regenerates old
days on the next ordinary build, no `--force` needed. That is what makes it
cheap enough for `aw backup` to run the build itself, so the twice-daily
LaunchAgent keeps the diary current with no extra schedule. A model that is
down costs a warning inside the backup message and nothing else — the snapshot
is still committed and the day is retried on the next run.

The summarizer is `agy --model gemini-3.8-flash-low` (Antigravity's CLI, asked
for JSON against a schema). Set `AW_SUMMARIZER` to any command line to use
something else; it runs through `sh -c` with the prompt appended as its last
argument, so `AW_SUMMARIZER='my-llm --model x'` becomes
`my-llm --model x "<prompt>"`. Whatever answers, the result is checked before
it is kept: a project the model invented is dropped, a `mark` that is not
really inside its headline is dropped, and bullets are capped at three.

`aw watch` renders the same grouping with ANSI colors — green working, yellow
waiting, magenta review — and hides done tasks unless `--all` is supplied.

When no ID is supplied, `aw start` allocates a local, human-readable ID such as
`AW-0001`. Allocation is serialized with a file lock, so concurrent agents that
share the same `AW_HOME` cannot receive the same ID. A manual ID such as
`CB-142` is still accepted and can never overwrite an existing task.

Use `aw current` to see the active tasks bound to the current Git worktree
(`--id-only` prints one ID per line, newest first). A worktree may hold
several active tasks at once — register one task per piece of work and keep
each cue scoped to its own task.

By default, task files live in `~/.agent-work/tasks`. Set `AW_HOME` to use a
different location. Git directory, branch, and dirty state are captured from
the directory where `aw start` or `aw update` runs.

## Agent integration

The first integration can be a single instruction instead of a complex hook:

> Before finishing a meaningful work turn, run `aw update <task-id>` with a
> one-line `--summary` and one-line `--next`. Use `--state waiting`,
> `--state review`, or `aw done` only when the task actually changes state.

## Test

```bash
cargo test
cargo clippy --all-targets --all-features -- -D warnings
```
