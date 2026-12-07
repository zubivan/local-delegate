#!/usr/bin/env bash
# Set up the worker harnesses (docs/harnesses.md) in private locations, leaving global npm untouched.
#   scripts/setup-harnesses.sh             pi (the default worker harness) + rg/fd for its grep/find tools
#   scripts/setup-harnesses.sh --compare   ...and qwen-code + codex, only to re-run the harness comparison
#   scripts/setup-harnesses.sh --guards    ...and little-coder's pi guard extensions (harness pi+guards)
# pi is used from PATH if present, else installed into ~/.local/state/ldg/harnesses.
set -euo pipefail
command -v npm >/dev/null || { echo "needs node/npm: brew install node"; exit 1; }
S="$HOME/.local/state/ldg"
P="$S/harnesses"
mkdir -p "$P"
pkgs=()
command -v pi >/dev/null || pkgs+=(@earendil-works/pi-coding-agent@latest)
[[ "${1:-}" == "--compare" ]] && pkgs+=(@qwen-code/qwen-code@latest @openai/codex@latest)
if [[ "${1:-}" == "--guards" ]]; then
  # unpacked, not installed: pi loads the extensions' index.ts files directly (-e); pinned version, reviewed
  mkdir -p "$P/pkgs/plc" && (cd "$P/pkgs" && npm pack pi-little-coder@1.20.0 --silent >/dev/null \
    && tar -xzf pi-little-coder-1.20.0.tgz -C plc) && echo "installed: pi-little-coder 1.20.0 guards"
fi
((${#pkgs[@]})) && npm install --silent --no-fund --no-audit --prefix "$P" "${pkgs[@]}"
ls "$P/node_modules/.bin" 2>/dev/null | grep -E '^(qwen|codex|pi)$' | sed 's/^/installed: /' || true

# pi's grep/find tools need rg and fd. ldg runs pi offline in a sandbox with a private home, where pi can't
# download them, so fetch them now (pi's own downloader, from the GitHub releases) into that home's bin dir.
PI=$(command -v pi || echo "$P/node_modules/.bin/pi")
# realpath: BSD readlink (macOS) has no -f, so resolve the pi binary with node (already
# required above); under `set -euo pipefail` the old `readlink -f` aborted the whole
# script on macOS before rg/fd were installed. realpathSync follows the .bin symlink
# to the package file; dirname + '..' is the package root (holds dist/utils/tools-manager.js).
PKG=$(PI_PATH="$PI" node --input-type=module -e "import {realpathSync} from 'node:fs'; import {dirname, resolve} from 'node:path'; console.log(resolve(dirname(realpathSync(process.env.PI_PATH)), '..'));" )
mkdir -p "$S/hhome/pi"
HOME="$S/hhome/pi" node --input-type=module -e "
  const m = await import('$PKG/dist/utils/tools-manager.js');
  for (const t of ['rg', 'fd']) console.log('pi tool:', t, '->', await m.ensureTool(t, true));"
command -v opencode >/dev/null || [[ -x "$HOME/.opencode/bin/opencode" ]] || echo "(optional) opencode: curl -fsSL https://opencode.ai/install | bash"
