#!/usr/bin/env bash
# Install local-delegate without cloning the repository:
#
#   curl -fsSL https://github.com/zubivan/local-delegate/releases/latest/download/install.sh | bash
#   curl -fsSL …/install.sh | bash -s -- --register --server-env --hooks     # with setup.sh's options
#
# Downloads this platform's release bundle (default: the latest release; LDG_VERSION=vX.Y.Z for another),
# checks its .sha256 and unpacks it to ~/.local/share/local-delegate (LDG_HOME), replacing an earlier copy.
# Then it runs the bundle's scripts/setup.sh, which installs the bundled ldg, pulls the models and, with its
# options, registers ldg with Claude Code. The bundle stays: the skills are linked from it, and its
# scripts/revert-setup.sh undoes the setup.
set -euo pipefail

# Everything runs from main, called on the last line: bash has read the whole script before any of it runs,
# so nothing below can read the rest of the piped script as its input.
main() {
  local repo="${LDG_REPO:-zubivan/local-delegate}"
  local home="${LDG_HOME:-$HOME/.local/share/local-delegate}"
  local version="${LDG_VERSION:-}"
  say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
  command -v curl >/dev/null || { echo "install needs curl"; exit 1; }
  command -v tar >/dev/null || { echo "install needs tar"; exit 1; }

  if [[ -z "$version" ]]; then
    # releases/latest redirects to releases/tag/<tag>: no API call, no rate limit
    version=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")
    version=${version##*/}
    [[ $version == v* ]] || { echo "could not find the latest release of $repo"; exit 1; }
  fi
  [[ $version == v* ]] || version="v$version"

  local target
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
    Linux-aarch64|Linux-arm64) target=aarch64-unknown-linux-gnu ;;
    *) echo "no release for $(uname -s) $(uname -m): build from a clone with scripts/setup.sh --from-source"; exit 1 ;;
  esac

  local name="ldg-$version-$target" tmp
  say "local-delegate $version ($target) -> $home"
  tmp=$(mktemp -d)
  local url="https://github.com/$repo/releases/download/$version/$name.tar.gz"
  curl -fsSL "$url" -o "$tmp/$name.tar.gz" && curl -fsSL "$url.sha256" -o "$tmp/$name.tar.gz.sha256" \
    || { echo "could not download $url (is there such a release?)"; exit 1; }
  if command -v sha256sum >/dev/null; then (cd "$tmp" && sha256sum -c --quiet "$name.tar.gz.sha256")
  else (cd "$tmp" && shasum -a 256 -c --quiet "$name.tar.gz.sha256"); fi || { echo "checksum mismatch: not installing"; exit 1; }
  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
  [[ -f "$tmp/$name/scripts/setup.sh" ]] || { echo "$version predates self-contained releases (need v0.1.2 or later)"; exit 1; }
  # Replace the previous copy as a whole: the skill links point into it, so it keeps its path.
  mkdir -p "$(dirname "$home")"
  rm -rf "$home.old"
  if [[ -e "$home" ]]; then mv "$home" "$home.old"; fi
  mv "$tmp/$name" "$home"
  rm -rf "$tmp" "$home.old"

  bash "$home/scripts/setup.sh" "$@"
  say "installed from $home (undo the setup with $home/scripts/revert-setup.sh)"
}

main "$@"
