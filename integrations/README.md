# aw agent integrations

Everything an LLM agent needs to keep the cue board current lives here and is
managed by this repository. `./install.sh` (repo root) symlinks these files
into place, so editing them here updates every agent at once:

| Path | Installed as | Purpose |
|---|---|---|
| `claude-skill/` | `~/.claude/skills/aw` | Claude Code skill: task cues + `aw milestone` global view workflow |
| `codex-skill/` | `~/.codex/skills/aw` | Codex skill (`$aw`): task cues + `aw milestone` global view workflow |
| `agy-skill/` | `~/.gemini/config/skills/aw` | Antigravity CLI (`agy`) skill: task cues + `aw milestone` global view workflow |
| `hooks/aw-session-start.sh` | `~/.claude/hooks/` | Injects the worktree's tasks + integration rules at session start; shared by Claude and Codex (pass `codex` as the first argument) |
| `hooks/aw-stop-reminder.sh` | `~/.claude/hooks/` | Blocks a stopping session once when its tasks are >30 min stale |
| `hooks/aw-ping.sh` | `~/.claude/hooks/` | Heartbeat: records active time for the task this conversation is writing (shared by Claude and Codex). Wire it on PostToolUse (every tool call) AND UserPromptSubmit + Stop (turn boundaries), so a turn's lead-in and tail count too and totals converge with the agent's own "worked for N" number |

## Hook wiring (one-time, manual)

The hook scripts only run once they are registered. Add to
`~/.claude/settings.json`:

```json
"hooks": {
  "SessionStart": [
    { "matcher": "*", "hooks": [ { "type": "command",
      "command": "bash '<HOME>/.claude/hooks/aw-session-start.sh'", "timeout": 10 } ] }
  ],
  "Stop": [
    { "hooks": [ { "type": "command",
      "command": "bash '<HOME>/.claude/hooks/aw-stop-reminder.sh'", "timeout": 10 } ] }
  ],
  "PostToolUse": [
    { "matcher": "*", "hooks": [ { "type": "command",
      "command": "bash '<HOME>/.claude/hooks/aw-ping.sh'", "timeout": 10, "async": true } ] }
  ]
}
```

For Codex, add the same two entries to `~/.codex/hooks.json`, with the
session-start command ending in `... aw-session-start.sh' codex` so the
injected instructions tell Codex to pass `--agent codex --session-id <id>`
explicitly (Claude sessions auto-detect via `CLAUDE_CODE_SESSION_ID`).

For Antigravity CLI (`agy`), no manual hook wiring is needed for the skill:
`agy` automatically discovers global skills under
`~/.gemini/config/skills/<name>/SKILL.md` once `./install.sh` creates the
symlink.

Merge into the existing arrays — both files may already carry hooks from
other tools.

## Design notes

- Session identity: `aw start`/`aw update` auto-detect the writing agent from
  `CLAUDE_CODE_SESSION_ID` / `CODEX_SESSION_ID`, with `AW_AGENT` /
  `AW_SESSION_ID` as the generic override for other tools.
- The stop reminder guards against hosts that do not set `stop_hook_active`
  with a 20-minute sentinel file (`$AW_HOME/.stop-reminder-stamp`), so it can
  never block in a loop.
- Cue style rules (natural Taiwanese Mandarin full sentences, no telegraphic
  compression) are duplicated into all three skills (`claude-skill`,
  `codex-skill`, `agy-skill`) and the session-start hook on purpose: the hook
  covers sessions where the skill never triggers.
- Milestone workflow rules (only use milestones for multi-session / multi-PR
  initiatives; Plan → Map via `aw milestone sync`, Spec → DoD via
  `aw milestone checks --set`, Execution → Auto-progress via
  `aw milestone check` / `aw milestone stage`) are documented across all three
  skills so every agent keeps `/milestones` current without manual PM work.
