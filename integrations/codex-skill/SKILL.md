---
name: aw
description: Maintain a concise Active Work cue for the current task and track multi-session milestones with the local `aw` CLI. Use when the user explicitly invokes `$aw` to start or resume tracked work, inspect active work, update the current cue, mark work waiting or ready for review, finish a tracked task, or manage `aw milestone` global views.
---

# Active Work

Use `aw` as a cue board, not as a task tracker or event log. Keep only the
current state and next action.

## Route the request

- For a status or resume request, run `aw current` in the current worktree. Run
  `aw` only when the user asks for the global list.
- For work to perform, run `aw current --id-only` before changing files.
  Continue the existing task only when its cue matches the requested work.
- If no current task matches the work at hand, run `aw start` with a short
  title, one-sentence summary, and exact next action. Omit the ID so `aw`
  allocates one. Supply an ID only when the user explicitly provides an
  external task or issue ID. A worktree may hold several active tasks; never
  stuff unrelated progress into an existing task's cue — start a new task
  instead.

Example:

```bash
aw start \
  --project YourClinic \
  --title "Fix invoice rounding" \
  --summary "Starting investigation of the invoice total mismatch" \
  --next "Reproduce the mismatch with a focused test"
```

Capture the ID printed by `aw start`. Never invent an `AW-NNNN` ID; allocation
and collision prevention belong to the CLI.

## Queue future work instead of starting it

When the user says 「之後想做 X」「記到待辦」「先排著」, the work is not starting
now. Queue it — never `aw start`, which would put a thing nobody is doing on
the active board:

```bash
aw add --project YourClinic --title "發票四捨五入"     # run in the project dir
aw add --dir ~/code/landtop --title "Upgrade Rails"   # or name the worktree
aw backlog                                            # the queue, by project
aw remove AW-0031                                     # drop it — backlog only
aw kick AW-0031 --agent codex                         # hand it to an agent
```

`aw kick` flips the item to `working` and launches an agent with a prompt that
names the task ID. If THIS conversation was started that way, the prompt names
your task: use `aw update <that ID>` from the first turn instead of `aw start`.

## Record authorship so `aw resume` works

Every `aw start` / `aw update` should carry `--agent codex --session-id <id>`,
using the session ID injected by the SessionStart hook (the "[aw 工作看板]"
context block names it). This lets `aw resume <task-id>` print or launch
`codex resume <session-id>` later. If no session ID was injected, pass at
least `--agent codex`. (Claude Code sessions auto-detect via environment
variables; Codex must pass the flags explicitly.)

## Keep the cue useful

Perform the user's work normally. Before the final response, update the cue at
most once when the current state or next action changed:

```bash
aw update AW-0001 \
  --summary "Located rounding before tax aggregation" \
  --next "Move rounding to the final total and rerun the focused spec"
```

Each time a concrete outcome lands (a bug fixed, a feature finished, a
thing verified), also append one `--detail "<what was done>"` bullet — it
accumulates (never overwritten) and feeds the monthly `aw time` report.
One sentence per bullet, outcome not process, same mandatory style.

Use these states deliberately:

- `backlog`: queued for later, nobody is working on it; created only by
  `aw add` and hidden from `aw`, `aw watch`, and `aw current`.
- `working`: more agent work remains.
- `waiting`: a concrete user decision or external dependency is required.
- `review`: implementation is ready for the user to inspect.
- `done`: the requested outcome is complete and verified; prefer `aw done`.

Keep `summary` and `next` to one sentence each. Record conclusions, not command
history. Do not include secrets, credentials, patient data, or other sensitive
content.

### Style (mandatory — the user reads cues on a dashboard)

Write summary/next as natural, complete Taiwanese Mandarin sentences, read
hours later by someone with no session context. Each must stand alone: what got
done / what to do next, and why, in plain words.

- FORBIDDEN: telegraphic compression, stacked-noun shorthand, invented
  abbreviations. Bad: 「照四型分型改寫其餘八卡並更新 STYLE.md」. Good:
  「patients.md 的版型定案後，把其餘八張功能卡改成同一種格式，並同步更新
  STYLE.md」.
- "One sentence" means one clear sentence, not maximum compression — a clear
  25-character sentence beats a cryptic 12-character one every time.
- Full-width punctuation for Chinese text; English terms sit inline with
  half-width spaces around them (「更新 STYLE.md 並跑 specs」).

For a blocker:

```bash
aw update AW-0001 \
  --state waiting \
  --summary "Implementation is blocked on the overlap policy" \
  --next "Wait for the user to choose whether overlaps are allowed"
```

The `--ask` trigger is EXPLICIT. You MUST set it before ending a turn whose
closing is one of: (a) an options question to the user, (b) alternatives laid
out for the user to pick, (c) wording like 「等你確認」「要嗎」「跟我說一聲」.
Otherwise do NOT set it. Record WHAT is being asked (one or two sentences,
options included, same mandatory style); clear it with `--ask ""` once the
user decides. `aw done` clears it too.

```bash
aw update AW-0001 --ask "重疊時段要直接擋下，還是允許但顯示警告？擋下較安全，警告較彈性。"
```

For completion:

```bash
aw done AW-0001 --summary "Implemented and verified invoice rounding"
```

If an `aw` command fails, do not silently claim that the cue was updated.
Continue safe task work when possible and report the cue failure briefly.

## Milestones / Global View (`aw milestone`)

Use milestones **only for multi-session / multi-PR initiatives** — never for
one-off bug fixes or single-turn tasks. Milestones power `/milestones` in
`aw serve` without duplicating task cues.

- **Plan → Map**: After an architecture or planning discussion, offer to (or
  run) `aw milestone sync <file-or-dash>` to write the milestone (`endgame`,
  `items[]`, `depends_on[]`, initial `checks[]`).
- **Spec → DoD**: Queued items do not need full exit criteria up front. When
  finishing the `spec` stage on an item, populate 2–4 concrete, outcome-based
  `checks` via `aw milestone checks <mid> <iid> --set ...`. Record **outcomes
  only** (observable completion states), never implementation steps like "edit
  controller" or "run lint".
- **Execution → Auto-progress**: When running `aw update` (or `aw done`) on a
  task linked to a milestone item, also check off completed exit criteria
  (`aw milestone check <mid> <iid> <1-based-index>`) and advance stage
  (`aw milestone stage <mid> <iid> <stage>`) when moving phases.

```bash
aw milestone list [--project <p>] [--json]
aw milestone show <mid> [--json]
aw milestone init --id <mid> --project <p> --title "<t>" --endgame "<e>" [--due YYYY-MM-DD]
aw milestone sync <file-or-dash>   # upsert milestone JSON from file or stdin (`-`)
aw milestone item add <mid> --id <iid> --title "<t>" \
  [--stage queued|spec|build|verify|deploy|done] \
  [--depends-on <dep-id>...] [--check "<outcome>"...]
aw milestone checks <mid> <iid> --set "<outcome 1>" "<outcome 2>" ...
aw milestone check <mid> <iid> <1-based-index> [--undo]
aw milestone stage <mid> <iid> <stage>
aw milestone link <mid> <iid> <aw-id> [--unlink]
aw milestone wait <mid> <iid> --reason "<who / what>"
aw milestone wait <mid> <iid> --clear
aw milestone kick <mid> <iid> [--agent claude|codex] [--worktree] [--print] [-- <extra>...]
aw milestone delete <mid>
```

Stages: `queued`, `spec`, `build`, `verify`, `deploy`, `done`.

## Preserve isolation

Different agents and LLMs may share the same `~/.agent-work` store safely
because `aw` allocates IDs under a file lock and writes each task atomically.
Do not set a different `AW_HOME` unless the user explicitly requests an
isolated store. A worktree may hold several active tasks (`aw current` lists
them all); keep each task's cue scoped to its own piece of work.

If `aw` is unavailable, report that it must be installed from
`/Users/take5/workspace/playground/active-work` with `cargo install --path .`.
