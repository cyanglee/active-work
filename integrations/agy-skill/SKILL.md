---
name: aw
description: >-
  Interact with the `aw` (Active Work) CLI — the user's local cue board and
  milestone global view. Use whenever the user asks what they are working on
  (我在做什麼 / 現在有哪些工作 / active work / 手上的任務 / 里程碑進度),
  wants to start, update, queue, or finish tracked work (`aw start`, `aw update`,
  `aw add`, `aw done`), or plans and tracks multi-session / multi-PR initiatives
  with `aw milestone`. Also use proactively when starting substantial project
  work or finishing a meaningful work turn. NOT for billed hours, timesheets, or
  session time reports — that is kilok / time-tracker, not aw.
---

# aw — Active Work cue board & Milestones

`aw` keeps one JSON snapshot per task (default `~/.agent-work/tasks/`,
overridable with `AW_HOME`) and one JSON file per multi-session milestone
(`~/.agent-work/milestones/`). Tasks are a cue board, not an event log: each
`aw update` replaces the task's current summary/next — history is not kept, so
write cues that stand on their own.

Binary is on PATH (`aw`). Source lives at
`/Users/take5/workspace/playground/active-work` if behavior questions come up.

## Core rule: run from the project directory

`aw start` and `aw update` capture git directory, branch, and dirty state from
the cwd. Always `cd` to (or run within) the project being worked on, not `$HOME`
or a scratch dir — otherwise the task binds to the wrong worktree and
`aw current` won't find it later.

A worktree may hold several active tasks at once. `aw current` lists all of
them (`--id-only` prints one ID per line, newest first). Register a NEW task
when the work at hand does not match any existing task in this worktree —
never stuff unrelated progress into an existing task's cue. When several tasks
are active, `aw resume` and update flows need an explicit task ID.

When running from Antigravity CLI (`agy`), pass `--agent agy` on `aw start` /
`aw update` (or set `AW_AGENT=agy` / `AW_SESSION_ID` if available) so the board
accurately records authorship.

## Task commands

```bash
# Read the board (bare `aw` = `aw list`; done tasks hidden without --all)
aw                       # active tasks
aw list --all            # includes done

# Resolve the task bound to the current worktree
aw current               # full card; exit 1 + stderr message if none
aw current --id-only     # just the ID — use this in scripts/checks

# Start (ID auto-allocated as AW-NNNN unless one is supplied)
aw start --agent agy --project ClinicBase --title "Fix invoice rounding" \
  --summary "Reproduced the bug" --next "Inspect the calculator"
aw start CB-142 --agent agy --title "..."   # manual ID; fails if it already exists

# Update the cue (any subset of flags)
aw update AW-0001 --agent agy --summary "Found rounding point" --next "Run invoice specs"
aw update AW-0001 --agent agy --state review --next "Review the diff"

# Work log for time reports — append one bullet per concrete outcome
# (a bug fixed, a feature finished, a thing verified). Never overwritten;
# `aw time` lists them under the task. Repeatable in one call.
aw update AW-0001 --agent agy --detail "把四捨五入移到總計之後，發票金額不再差一元"
aw done AW-0001 --summary "..." --detail "補了 invoice specs 三個案例"

# Pending decision — set --ask when the turn ends with an unanswered question
# to the user (options, alternatives, or a request for confirmation); the
# dashboard shows it as a blocker, so leave it empty otherwise.
# Record WHAT is being asked (one or two sentences, options included).
aw update AW-0001 --agent agy --ask "資料表要沿用 legacy 欄位還是開新表？沿用省時間，新表乾淨。"
aw update AW-0001 --agent agy --ask ""   # cleared after the user decides (aw done also clears)

# Backlog — work the user wants LATER, not now. Never `aw start` for this.
aw add --project ClinicBase --title "發票四捨五入"    # queue it (run in the project dir)
aw add --dir ~/code/landtop --title "Upgrade Rails"  # or name the worktree
aw backlog                                           # the queue, grouped by project
aw remove AW-0031                                    # drop it — backlog items only

# Hand a queued item to an agent; it flips to working and gets a prompt that
# names the task ID, so that session updates AW-0031 instead of aw start.
aw kick AW-0031                   # claude --bg in the task's directory
aw kick AW-0031 --worktree        # claude in its own worktree (claude only)
aw kick AW-0031 --agent codex     # codex exec, detached; log under $AW_HOME/runs/
aw kick AW-0031 --print           # show the command and prompt, launch nothing

# Finish
aw done AW-0001 --summary "Verified and complete"

# Resume the conversation that recorded a task
aw resume AW-0001          # prints the resume command
aw resume AW-0001 --exec   # launches it directly in the task's worktree
```

States: `backlog` (queued, not started — only `aw add` creates it), `working`
(default), `waiting` (blocked on something external), `review` (awaiting
review), `done`. Change state only when the task actually changes state —
routine progress is just `--summary`/`--next`. Backlog items are hidden from
`aw`, `aw watch`, and `aw current`.

## Milestones / Global View (`aw milestone`)

Milestones add a lightweight global view (`/milestones` in `aw serve`) on top of
regular tasks so the user can see endgame progress, remaining exit criteria, and
item dependencies across projects.

**When to use:** Only for **multi-session / multi-PR initiatives** (launches,
migrations, multi-deliverable epics). Never create a milestone for one-off bug
fixes or single-session tasks.

### Workflow

1. **Plan → Map**: After finishing an architecture or planning discussion for a
   multi-session initiative, offer to (or run) `aw milestone sync -` to write
   the milestone with its `endgame`, `items[]`, `depends_on[]`, and any initial
   `checks[]`. Validate that dependencies form a DAG (no cycles).
2. **Spec → DoD**: Queued items do **not** need full exit criteria up front.
   When finishing the `spec` stage on an item, populate 2–4 concrete,
   **outcome-based** `checks` via:
   ```bash
   aw milestone checks <mid> <iid> --set "<outcome 1>" "<outcome 2>" "<outcome 3>"
   ```
   Write **outcomes only** (observable completion states such as 「RSpec 交易還原與邊界測試全過」 or 「PR 審查通過並合併進 main」) — **never** implementation steps like "edit controller", "update schema", or "run lint".
3. **Execution → Auto-progress**: Whenever you run `aw update` (or `aw done`) on
   a task linked to a milestone item, keep the milestone in sync in the same
   turn:
   - Check off completed exit criteria: `aw milestone check <mid> <iid> <1-based-index>`
   - Advance the item stage when moving phases: `aw milestone stage <mid> <iid> <stage>`
     (`queued` | `spec` | `build` | `verify` | `deploy` | `done`)
   - Record or clear external blockers: `aw milestone wait <mid> <iid> --reason "<who / what>"` or `--clear`

### Milestone commands

```bash
# Inspect milestones
aw milestone list [--project <p>] [--json]
aw milestone show <mid> [--json]

# Create or upsert a milestone
aw milestone init --id <mid> --project <p> --title "<t>" --endgame "<e>" [--due YYYY-MM-DD]
aw milestone sync <file-or-dash>   # upsert full milestone JSON from file or stdin (`-`)

# Manage deliverable items
aw milestone item add <mid> --id <iid> --title "<t>" \
  [--stage queued|spec|build|verify|deploy|done] \
  [--depends-on <dep-id>...] [--check "<outcome>"...]
aw milestone stage <mid> <iid> <stage>
aw milestone checks <mid> <iid> --set "<outcome 1>" "<outcome 2>" ...
aw milestone check <mid> <iid> <1-based-index> [--undo]
aw milestone link <mid> <iid> <aw-id> [--unlink]
aw milestone wait <mid> <iid> --reason "<who / what>"
aw milestone wait <mid> <iid> --clear
aw milestone kick <mid> <iid> [--agent claude|codex] [--worktree] [--print] [-- <extra>...]
aw milestone delete <mid>
```

Example `aw milestone sync -` payload:

```bash
aw milestone sync - <<'EOF'
{
  "id": "cb-yili-golive",
  "project": "clinicbase",
  "title": "一粒麥子語言治療所正式上線",
  "endgame": "所有個案、課表與收費規則匯入 production，治療師完成 3 天實單試跑且帳務零誤差。",
  "due_date": "2026-12-18",
  "items": [
    {
      "id": "importer-v2",
      "title": "ClientBootstrap importer v2 對齊新版範本並開 PR",
      "stage": "spec",
      "checks": [],
      "depends_on": [],
      "aw_ids": [],
      "external_wait": null
    },
    {
      "id": "staging-dryrun",
      "title": "Staging 全量匯入演練與帳務核對",
      "stage": "queued",
      "checks": [],
      "depends_on": ["importer-v2"],
      "aw_ids": [],
      "external_wait": null
    }
  ]
}
EOF
```

## Writing good cues

- `--summary`: what is true NOW ("Found the rounding point in
  InvoiceCalculator#total"), not a diary entry.
- `--next`: the concrete next physical action ("Run invoice specs"),
  not a goal ("finish the feature"). The board's whole value is that the next
  action is executable at a glance.
- Keep the user's language: cues the user dictates in Chinese stay in Chinese.

### Style (mandatory — the user reads these on a dashboard)

Write summary/next as natural, complete Taiwanese Mandarin sentences, following
the user's ELI5 output style. They are read hours later by someone with no
session context, so each must stand alone: what got done / what to do next, and
why, in plain words.

- FORBIDDEN: telegraphic compression, stacked-noun shorthand, invented
  abbreviations. Bad: 「照四型分型改寫其餘八卡並更新 STYLE.md」. Good:
  「patients.md 的版型定案後，把其餘八張功能卡改成同一種格式，並同步更新
  STYLE.md」.
- "One line" means one sentence-length line, not maximum compression — a clear
  25-character sentence beats a cryptic 12-character one every time.
- English terms sit inline with half-width spaces around them
  (「更新 STYLE.md 並跑 specs」), full-width punctuation for Chinese text.

## Typical flows

**User asks what they're working on** → run `aw` (or `aw list --all` if they
ask about finished work too; run `aw milestone list` if they ask about overall
milestone progress) and present the output cleanly without re-tabulating.

**Starting a piece of work** → `cd` to the project, check
`aw current --id-only` first:
- No active task → `aw start --agent agy` with project, title, and an initial
  summary/next.
- A task whose cue MATCHES this work is active → `aw update --agent agy` that task.
- Only unrelated tasks are active → `aw start --agent agy` a new one; multiple
  active tasks per worktree are allowed.

**User says 「之後想做 X」「記到待辦」「先排著」** → this is future work, not
work starting now: `aw add --project <P> --title "<X>"` (run in the project
directory, or pass `--dir`). Never `aw start` — that would put a thing nobody
is doing on the active board. Confirm with the ID it prints.

**This conversation was started by `aw kick` or `aw milestone kick`** → the
kick-off prompt names the task ID (and milestone/item if kicked from a
milestone). Use `aw update <that ID>` from the first turn; do NOT `aw start` a
new task.

**During/after a work session** → before ending a meaningful work turn, run
`aw update <id> --agent agy` with a fresh one-line `--summary` and `--next`.
If the task is linked to a milestone item, also check off any completed exit
criteria (`aw milestone check`) and advance `stage` (`aw milestone stage`) if
the phase changed.

**Blocked / handed off** → `--state waiting` (waiting on external input) or
`--state review` (diff out for review), with `--next` saying what unblocks it.
Set `--ask` whenever the turn ends with an unanswered question/options for the
user; clear with `--ask ""` once answered.

**Done** → `aw done <id> --summary "<outcome>"`. If linked to a milestone item,
verify remaining `checks` and advance the item to `done` when all exit criteria
are satisfied.

## Failure modes (all exit 1 with a message on stderr)

- `no active task in <dir>` — nothing bound to this worktree; start one or the
  user asked in the wrong directory.
- `multiple active tasks in this worktree: ...` — from `aw resume` without an
  ID; pass the task ID explicitly.
- `task X already exists` — manual ID collision on `aw start`; use `aw update`.
- `task X does not exist` — typo'd ID on update/done; run `aw list --all` to
  find the right one.
- Milestone DAG / reference errors — `aw milestone sync` and `item add` reject
  cycles or unknown `depends_on` IDs.

## Programmatic access

- Task files: plain JSON at `$AW_HOME/tasks/<ID>.json` (default
  `~/.agent-work/tasks/`) with fields: `id`, `project`, `title`, `state`,
  `summary`, `next`, `ask`, `details`, `updated_at`, `directory`, `branch`,
  `dirty`, `agent`, `session_id`, `sessions`, and `kickoff`.
- Milestone files: plain JSON at `$AW_HOME/milestones/<id>.json` with fields:
  `id`, `project`, `title`, `endgame`, `due_date`, `updated_at`, and `items[]`
  (`id`, `title`, `stage`, `checks[]`, `depends_on[]`, `aw_ids[]`,
  `external_wait`).
- Read them with `jq` when a script needs structured data; use the CLI for
  everything else.
