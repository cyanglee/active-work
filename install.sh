#!/bin/bash
# Install the aw binary and wire the Claude Code / Codex / Antigravity CLI (agy) integrations.
# Integrations are symlinked back into this repository, so `git pull`
# updates the skills and hooks everywhere at once.
set -euo pipefail

REPO="$(cd "$(dirname "$0")" && pwd)"

echo "==> Installing aw binary (cargo install)"
cargo install --path "$REPO"

link() {
  local src=$1 dst=$2
  if [ -e "$dst" ] && [ ! -L "$dst" ]; then
    local backup="$dst.bak.$(date +%Y%m%d%H%M%S)"
    mv "$dst" "$backup"
    echo "    backed up existing $dst -> $backup"
  fi
  mkdir -p "$(dirname "$dst")"
  ln -sfn "$src" "$dst"
  echo "    $dst -> $src"
}

echo "==> Linking Claude Code integration"
link "$REPO/integrations/claude-skill" "$HOME/.claude/skills/aw"
link "$REPO/integrations/hooks/aw-session-start.sh" "$HOME/.claude/hooks/aw-session-start.sh"
link "$REPO/integrations/hooks/aw-stop-reminder.sh" "$HOME/.claude/hooks/aw-stop-reminder.sh"
link "$REPO/integrations/hooks/aw-ping.sh" "$HOME/.claude/hooks/aw-ping.sh"

if [ -d "$HOME/.codex" ]; then
  echo "==> Linking Codex integration"
  link "$REPO/integrations/codex-skill" "$HOME/.codex/skills/aw"
else
  echo "==> Skipping Codex integration (~/.codex not found)"
fi

if [ -d "$HOME/.gemini/config" ] || command -v agy >/dev/null 2>&1; then
  echo "==> Linking Antigravity CLI (agy) integration"
  link "$REPO/integrations/agy-skill" "$HOME/.gemini/config/skills/aw"
else
  echo "==> Skipping Antigravity CLI (agy) integration (~/.gemini/config not found and agy not on PATH)"
fi

if [ "$(uname)" = "Darwin" ]; then
  echo "==> Installing twice-daily backup LaunchAgent (aw backup)"
  AW_BIN="$(asdf which aw 2>/dev/null || command -v aw)"
  AW_HOME_DIR="${AW_HOME:-$HOME/.agent-work}"
  PLIST="$HOME/Library/LaunchAgents/com.active-work.backup.plist"
  mkdir -p "$HOME/Library/LaunchAgents" "$AW_HOME_DIR"
  sed -e "s|__AW_BIN__|$AW_BIN|g" -e "s|__AW_HOME__|$AW_HOME_DIR|g" \
    "$REPO/integrations/launchd/com.active-work.backup.plist" > "$PLIST"
  launchctl bootout "gui/$(id -u)/com.active-work.backup" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "$PLIST"
  echo "    $PLIST (daily at 10:00 and 22:00; log: $AW_HOME_DIR/backup.log)"
fi

cat <<'EOF'

Done. One manual step remains if the hooks are not wired yet:
register the SessionStart and Stop hooks in ~/.claude/settings.json
(and ~/.codex/hooks.json for Codex). The exact JSON snippets are in
integrations/README.md.
EOF
