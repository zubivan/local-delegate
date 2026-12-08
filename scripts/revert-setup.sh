#!/usr/bin/env bash
# Undo scripts/setup.sh using the snapshot it took before changing anything.
#   scripts/revert-setup.sh                  revert using the latest snapshot
#   scripts/revert-setup.sh <snapshot-dir>   ...or a specific one (~/.local/state/ldg/setup-snapshots/*)
#   --dry-run                                only print what would be done
# Reverts: Claude Code hooks + status line (only ldg's entries are removed, the rest of settings.json is kept),
# the user-scope MCP registration, the skill symlinks, the Ollama launchctl env, and, if they did not exist
# before, the ld-* aliases and the ldg binary (wherever setup installed it). Pulled base models are kept (remove them with `ollama rm`).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
DRY=0; SNAP=""
for a in "$@"; do
  case $a in
    --dry-run) DRY=1 ;;
    *) SNAP=$a ;;
  esac
done
if [[ -z "$SNAP" ]]; then
  SNAP=$(ls -1d "$HOME"/.local/state/ldg/setup-snapshots/*/ 2>/dev/null | tail -1 || true)
fi
SNAP=${SNAP%/}
[[ -n "$SNAP" && -d "$SNAP" ]] || { echo "no setup snapshot found (setup.sh takes one on every run)"; exit 1; }

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
run() { if [[ $DRY == 1 ]]; then echo "   would run: $*"; else "$@"; fi; }
before() { [[ "$(cat "$SNAP/$1" 2>/dev/null)" == yes ]]; }
say "reverting with snapshot $SNAP"
OS=$(uname -s)

# where setup installed ldg (~/.local/bin from a release, ~/.cargo/bin from source; older snapshots: the latter)
LD=$(cat "$SNAP/ldg-path" 2>/dev/null || echo "$HOME/.cargo/bin/ldg")
INSTALLED=$LD
[[ -x "$LD" ]] || LD="$ROOT/ldg"                    # a release bundle
[[ -x "$LD" ]] || LD="$ROOT/target/release/ldg"     # a clone
if [[ -x "$LD" ]]; then
  say "removing ldg's hooks and status line from ~/.claude/settings.json"
  run "$LD" hooks uninstall
else
  echo "   ldg binary not found: cannot remove hooks surgically. The pre-setup copy is $SNAP/settings.json"
fi

if before mcp-registered; then
  say "MCP server local-delegate was registered before: left in place"
else
  say "removing the user-scope MCP registration"
  run claude mcp remove --scope user local-delegate || true
fi

say "removing skill symlinks that point here (and were not there before)"
for l in "$HOME"/.claude/skills/*; do
  [[ -L "$l" ]] || continue
  n=$(basename "$l")
  case "$(readlink "$l")" in "$ROOT"/.claude/skills/*|"$ROOT"/skills/*) ;; *) continue ;; esac
  if grep -qx "$n" "$SNAP/skills.txt" 2>/dev/null; then echo "   keep $n (existed before)"; continue; fi
  run rm "$l" && echo "   $n"
done

if grep -qx -- --server-env "$SNAP/flags" 2>/dev/null; then
  if [[ $OS == Darwin ]]; then
    say "restoring the Ollama launchctl env"
    while IFS='=' read -r k v; do
      if [[ -z "$v" ]]; then run launchctl unsetenv "$k"; else run launchctl setenv "$k" "$v"; fi
      echo "   $k=${v:-<unset>}"
    done < "$SNAP/launchctl.env"
    if [[ $DRY == 0 ]]; then osascript -e 'quit app "Ollama"' 2>/dev/null || true; sleep 2; open -a Ollama; fi
  else
    say "Ollama server env was set via a systemd drop-in"
    say "remove it with:  sudo rm /etc/systemd/system/ollama.service.d/ldg.conf && sudo systemctl daemon-reload && sudo systemctl restart ollama"
  fi
fi

say "removing ld-* aliases created by setup"
for m in ld-coder ld-fast ld-handoff; do
  if grep -qx "$m:latest" "$SNAP/models.txt" 2>/dev/null; then echo "   keep $m (existed before)"; continue; fi
  if [[ $DRY == 1 ]]; then
    echo "   would run: ollama rm $m"
  else
    ollama rm "$m" >/dev/null 2>&1 && echo "   $m" || true
  fi
done

if before ldg-installed; then
  say "ldg was installed before: left at $INSTALLED"
elif [[ $INSTALLED == "$HOME/.cargo/bin/ldg" ]]; then
  say "uninstalling ldg from ~/.cargo/bin"
  run cargo uninstall local-delegate
elif [[ -e $INSTALLED ]]; then
  say "removing $INSTALLED"
  run rm "$INSTALLED"
fi
say "done"
