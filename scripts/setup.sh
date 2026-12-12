#!/usr/bin/env bash
# One-shot setup for local delegation (macOS on Apple silicon, Linux x86_64/arm64). Runs from a release
# bundle (installs its ldg; see scripts/install.sh) or from a clone of the repository (downloads the release).
#   scripts/setup.sh                 install ldg, pull models, create aliases
#   scripts/setup.sh --from-source   ...building ldg from this checkout instead (needs Rust; installs to ~/.cargo/bin)
#   scripts/setup.sh --version vX.Y.Z  ...installing that release (default: the version in Cargo.toml)
#   scripts/setup.sh --register      ...and register the MCP server + symlink skills for all your projects
#   scripts/setup.sh --server-env    ...and set recommended Ollama server env (restarts Ollama.app)
#   scripts/setup.sh --hooks         ...and install the token-budget handoff guard + status line (user settings)
# The release binary goes to ~/.local/bin (override: LDG_BIN_DIR=<dir>).
# Override models: LD_SMART=<tag> LD_FAST=<tag> LD_HANDOFF=<tag> scripts/setup.sh (choices: docs/benchmarks.md)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
SMART=${LD_SMART:-qwen4:35b-a3b-dflash2-nvfp4}
FAST=${LD_FAST:-qwen4:35b-a3b-dflash2-nvfp4}
# Unattended handoff runs: the most reliable model in docs/benchmarks.md (currently the same as ld-coder).
HANDOFF=${LD_HANDOFF:-qwen4:35b-a3b-dflash2-nvfp4}
ARGS=("$@")
REGISTER=0; SERVER_ENV=0; HOOKS=0; FROM_SOURCE=0
# A release bundle has the binary at its top and the skills in skills/; a clone has Cargo.toml and .claude/skills.
BUNDLED=0; [[ -x "$ROOT/ldg" && ! -f "$ROOT/Cargo.toml" ]] && BUNDLED=1
SKILLS="$ROOT/.claude/skills"; [[ $BUNDLED == 1 ]] && SKILLS="$ROOT/skills"
VERSION=""
[[ -f "$ROOT/Cargo.toml" ]] && VERSION="v$(sed -nE 's/^version = "(.*)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
REPO=${LDG_REPO:-zubivan/local-delegate}
BIN_DIR=${LDG_BIN_DIR:-$HOME/.local/bin}
while (($#)); do
  case $1 in
    --register) REGISTER=1 ;;
    --server-env) SERVER_ENV=1 ;;
    --hooks) HOOKS=1 ;;
    --from-source) FROM_SOURCE=1 ;;
    --version) VERSION=${2:?--version needs a tag, e.g. v0.1.2}; shift; BUNDLED=0 ;;
    *) echo "unknown flag $1"; exit 2 ;;
  esac
  shift
done
[[ -z $VERSION || $VERSION == v* ]] || VERSION="v$VERSION"

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }

# Platform split: macOS uses launchctl + Ollama.app; Linux uses systemd + the `ollama serve` CLI.
OS=$(uname -s)

# Snapshot what this run may change, so scripts/revert-setup.sh can put it back exactly.
SNAP="$HOME/.local/state/ldg/setup-snapshots/$(date +%Y%m%d-%H%M%S)"
mkdir -p "$SNAP"
if [[ $OS == Darwin ]]; then
  for k in OLLAMA_KEEP_ALIVE OLLAMA_MAX_LOADED_MODELS OLLAMA_NUM_PARALLEL; do
    printf '%s=%s\n' "$k" "$(launchctl getenv "$k" || true)" >> "$SNAP/launchctl.env"
  done
else
  : > "$SNAP/launchctl.env"
fi
(cd / && claude mcp get local-delegate >/dev/null 2>&1) && echo yes > "$SNAP/mcp-registered" || echo no > "$SNAP/mcp-registered"
ls -1 "$HOME/.claude/skills" 2>/dev/null > "$SNAP/skills.txt" || true
if [[ $FROM_SOURCE == 1 ]]; then LD="$HOME/.cargo/bin/ldg"; else LD="$BIN_DIR/ldg"; fi
echo "$LD" > "$SNAP/ldg-path"
[[ -e "$LD" ]] && echo yes > "$SNAP/ldg-installed" || echo no > "$SNAP/ldg-installed"
ollama list 2>/dev/null | awk 'NR>1{print $1}' > "$SNAP/models.txt" || true
[[ -f "$HOME/.claude/settings.json" ]] && cp "$HOME/.claude/settings.json" "$SNAP/settings.json"
printf '%s\n' ${ARGS[@]+"${ARGS[@]}"} > "$SNAP/flags"
say "snapshot of the current state: $SNAP (undo with scripts/revert-setup.sh)"

if [[ $OS == Darwin ]]; then
  command -v ollama >/dev/null || { echo "Install Ollama first: brew install --cask ollama"; exit 1; }
  curl -sf localhost:11434/api/version >/dev/null || { say "starting Ollama"; open -a Ollama; sleep 5; }
else
  command -v ollama >/dev/null || { echo "Install Ollama first: https://ollama.com/download"; exit 1; }
  if curl -sf localhost:11434/api/version >/dev/null; then
    : # already running
  elif command -v systemctl >/dev/null && systemctl status ollama >/dev/null 2>&1; then
    say "starting Ollama"; systemctl start ollama || true; sleep 5
  elif command -v nohup >/dev/null; then
    say "starting Ollama in the background"; nohup ollama serve >/dev/null 2>&1 & sleep 5
  else
    say "start Ollama yourself"; echo "   run:  ollama serve   (or:  systemctl start ollama)"
  fi
fi
ver=$(curl -s localhost:11434/api/version | sed -E 's/.*"([0-9.]+)".*/\1/')
say "ollama $ver"
# The default model (qwen4 dflash2) needs 0.40.22; older servers fail to pull or load it.
min_ollama=0.40.22
if [[ -z ${LD_SMART:-}${LD_FAST:-}${LD_HANDOFF:-} && $(printf '%s\n' "$min_ollama" "$ver" | sort -V | head -1) != "$min_ollama" ]]; then
  echo "Ollama $ver is too old for the default models (needs $min_ollama+): update Ollama, or pick other models"
  echo "with LD_SMART=<tag> LD_FAST=<tag> LD_HANDOFF=<tag> (choices: docs/benchmarks.md)"; exit 1
fi

mkdir -p "$HOME/.local/state"
if [[ $FROM_SOURCE == 1 ]]; then
  [[ -f "$ROOT/Cargo.toml" ]] || { echo "--from-source needs a clone of the repository"; exit 1; }
  command -v cargo >/dev/null || { echo "--from-source needs Rust: https://rustup.rs"; exit 1; }
  say "building ldg from source"
  cargo install --path "$ROOT" --locked --quiet
elif [[ $BUNDLED == 1 ]]; then
  mkdir -p "$BIN_DIR"
  install -m 0755 "$ROOT/ldg" "$LD"
  say "installed $("$LD" --version) to $LD"
else
  [[ -n $VERSION ]] || { echo "which release? pass --version vX.Y.Z"; exit 1; }
  case "$OS-$(uname -m)" in
    Darwin-arm64) TARGET=aarch64-apple-darwin ;;
    Linux-x86_64) TARGET=x86_64-unknown-linux-gnu ;;
    Linux-aarch64|Linux-arm64) TARGET=aarch64-unknown-linux-gnu ;;
    *) echo "no release binary for $OS $(uname -m): use --from-source"; exit 1 ;;
  esac
  NAME="ldg-$VERSION-$TARGET.tar.gz"
  URL="https://github.com/$REPO/releases/download/$VERSION/$NAME"
  say "downloading ldg $VERSION ($TARGET)"
  DL=$(mktemp -d)
  curl -fsSL "$URL" -o "$DL/$NAME" && curl -fsSL "$URL.sha256" -o "$DL/$NAME.sha256" || {
    echo "   could not download $URL"
    echo "   (no release $VERSION? pick one with --version, or build with --from-source)"; exit 1; }
  if command -v sha256sum >/dev/null; then (cd "$DL" && sha256sum -c --quiet "$NAME.sha256")
  else (cd "$DL" && shasum -a 256 -c --quiet "$NAME.sha256"); fi || { echo "   checksum mismatch: not installing"; exit 1; }
  tar -xzf "$DL/$NAME" -C "$DL"
  mkdir -p "$BIN_DIR"
  install -m 0755 "$DL/ldg-$VERSION-$TARGET/ldg" "$LD"
  rm -rf "$DL"
  say "installed $("$LD" --version) to $LD"
fi
# Another ldg earlier on PATH would shadow this one.
if [[ "$(command -v ldg || true)" != "$LD" ]]; then
  say "note: ldg on your PATH is $(command -v ldg || echo "missing"), not $LD"
  echo "   put $(dirname "$LD") first on PATH (the MCP server and hooks use $LD either way)"
fi

if [[ $OS != Darwin ]]; then
  # The Linux sandbox is bubblewrap: workers can't be confined without it.
  if command -v bwrap >/dev/null 2>&1; then
    say "sandbox: bwrap found (bubblewrap is installed)"
  else
    say "sandbox: bwrap not found"
    if command -v apt >/dev/null 2>&1; then
      echo "   install it with:  apt install bubblewrap"
    elif command -v dnf >/dev/null 2>&1; then
      echo "   install it with:  dnf install bubblewrap"
    else
      echo "   install the bubblewrap package (provides the bwrap binary)"
    fi
  fi
fi

if [[ $SERVER_ENV == 1 ]]; then
  if [[ $OS == Darwin ]]; then
    say "setting Ollama server env (launchctl; persists until reboot, re-run after reboot)"
    # Keep the model warm: cold loads cost ~5-10s per delegation.
    launchctl setenv OLLAMA_KEEP_ALIVE 30m
    # Never hold two ~24 GB models at once on a 48 GB machine.
    launchctl setenv OLLAMA_MAX_LOADED_MODELS 1
    # Two parallel delegations share one loaded model (each gets its own KV slot).
    launchctl setenv OLLAMA_NUM_PARALLEL 2
    osascript -e 'quit app "Ollama"' 2>/dev/null || true; sleep 2; open -a Ollama; sleep 5
  else
    say "Ollama server env via a systemd drop-in (no sudo run here)"
    say "create /etc/systemd/system/ollama.service.d/ldg.conf with:"
    cat <<'EOF'
[Service]
Environment=OLLAMA_KEEP_ALIVE=30m
Environment=OLLAMA_MAX_LOADED_MODELS=1
Environment=OLLAMA_NUM_PARALLEL=2
EOF
    say "then apply it with:  sudo systemctl daemon-reload && sudo systemctl restart ollama"
  fi
fi

for m in $(printf '%s\n' "$SMART" "$FAST" "$HANDOFF" | sort -u); do
  say "pulling $m"; ollama pull "$m"
done

mk() { # alias base modelfile
  local tmp; tmp=$(mktemp)
  sed "s|{{MODEL}}|$2|" "$ROOT/modelfiles/$3" > "$tmp"
  ollama create "$1" -f "$tmp" >/dev/null && say "alias $1 -> $2"
  rm -f "$tmp"
}
mk ld-coder "$SMART" ld-coder.Modelfile
mk ld-fast "$FAST" ld-fast.Modelfile
mk ld-handoff "$HANDOFF" ld-handoff.Modelfile

if [[ $REGISTER == 1 ]]; then
  say "registering MCP server (user scope)"
  claude mcp remove --scope user local-delegate >/dev/null 2>&1 || true
  claude mcp add --scope user local-delegate \
    -e LOCAL_DELEGATE_LOG="$HOME/.local/state/local-delegate.jsonl" -- "$LD" mcp
  mkdir -p "$HOME/.local/state"
  say "linking skills into ~/.claude/skills (the repo stays the source of truth)"
  mkdir -p "$HOME/.claude/skills"
  for d in "$SKILLS"/*/; do
    n=$(basename "$d")
    if [[ -e "$HOME/.claude/skills/$n" && ! -L "$HOME/.claude/skills/$n" ]]; then
      echo "   skip $n: ~/.claude/skills/$n exists and is not a symlink"; continue
    fi
    ln -sfn "${d%/}" "$HOME/.claude/skills/$n" && echo "   $n"
  done
fi

if [[ $HOOKS == 1 ]]; then
  say "installing handoff guard hooks + status line into ~/.claude/settings.json (backup kept)"
  "$LD" hooks install
fi

"$LD" status
say "done. Try: ldg ask 'summarise this repo' -f 'src/*.rs'"
