#!/usr/bin/env bash
# Build, test and publish a release from this Mac: macOS arm64 natively, Linux arm64 and x86_64 in Apple
# `container` (https://github.com/apple/container; x86_64 runs under Rosetta).
#
#   scripts/release.sh vX.Y.Z            build and test into dist/vX.Y.Z/
#   scripts/release.sh vX.Y.Z --upload  ... then attach the tarballs to the GitHub release (gh)
#
# The tag must exist; the build uses a clean checkout of it, so uncommitted work never ships.
set -euo pipefail

tag="${1:?usage: scripts/release.sh vX.Y.Z [--upload]}"
upload="${2:-}"
repo="$(cd "$(dirname "$0")/.." && pwd)"
out="$repo/dist/$tag"
# Debian 11 (glibc 2.31): Linux binaries run on any distribution at least that old (Ubuntu 20.04+, Debian 11+,
# RHEL 9). The image's Rust is updated to the current stable before building.
image="docker.io/library/rust:bullseye"
max_glibc="2.31"

git -C "$repo" rev-parse -q --verify "refs/tags/$tag" >/dev/null || { echo "no tag $tag"; exit 1; }
[ "$(uname -s)-$(uname -m)" = "Darwin-arm64" ] || { echo "run this on an Apple silicon Mac"; exit 1; }
command -v container >/dev/null || { echo "needs Apple container: brew install container && container system start"; exit 1; }

src="$(mktemp -d)/ldg-$tag"
git -C "$repo" worktree add -q --detach "$src" "$tag"
trap 'git -C "$repo" worktree remove --force "$src"' EXIT
rm -rf "$out" && mkdir -p "$out"

package() { # package <binary> <target>
  local name="ldg-$tag-$2" stage
  stage="$(mktemp -d)/$name"
  mkdir -p "$stage"
  cp "$1" "$stage/ldg"
  cp "$src/README.md" "$src/LICENSE-MIT" "$src/LICENSE-APACHE" "$stage/"
  tar -czf "$out/$name.tar.gz" -C "$(dirname "$stage")" "$name"
  (cd "$out" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
  echo "packaged $name"
}

echo "== aarch64-apple-darwin (native)"
(cd "$src" && cargo clippy --release --locked -q --all-targets -- -D warnings && cargo test --release --locked -q && RUSTFLAGS="-D warnings" cargo build --release --locked -q)  # as CI: no warnings in the build
package "$src/target/release/ldg" aarch64-apple-darwin

for arch in arm64 amd64; do
  target=$([ "$arch" = arm64 ] && echo aarch64-unknown-linux-gnu || echo x86_64-unknown-linux-gnu)
  echo "== $target (container, $arch)"
  mkdir -p "$out/.bin-$arch"
  container run --rm --arch "$arch" -v "$src":/src -v "$out/.bin-$arch":/out -w /src \
    -e CARGO_TARGET_DIR=/tmp/target "$image" \
    sh -c 'rustup -q default stable >/dev/null 2>&1 && cargo test --release --locked -q && RUSTFLAGS="-D warnings" cargo build --release --locked -q && cp /tmp/target/release/ldg /out/ldg'
  need=$(strings "$out/.bin-$arch/ldg" | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sed 's/GLIBC_//' | sort -t. -k1,1n -k2,2n | tail -1)
  [ "$(printf '%s\n' "$need" "$max_glibc" | sort -t. -k1,1n -k2,2n | tail -1)" = "$max_glibc" ] \
    || { echo "$target needs glibc $need, newer than $max_glibc: it would not run on older distributions"; exit 1; }
  echo "$target needs glibc >= $need"
  package "$out/.bin-$arch/ldg" "$target"
  rm -rf "$out/.bin-$arch"
done

ls -l "$out"
if [ "$upload" = "--upload" ]; then
  gh release view "$tag" >/dev/null 2>&1 || gh release create "$tag" --verify-tag --generate-notes --title "$tag"
  gh release upload "$tag" "$out"/*.tar.gz "$out"/*.sha256 --clobber
  echo "uploaded to $(gh release view "$tag" --json url -q .url)"
fi
