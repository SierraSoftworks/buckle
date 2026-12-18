#!/usr/bin/env bash
# Fetches OpenTofu for the buckle-tofu integration tests
# (crates/buckle-tofu/tests/opentofu.rs) and prints the variable to export:
#
#   eval "$(scripts/opentofu.sh)"
#   cargo test -p buckle-tofu
#
# In GitHub Actions the variable goes to $GITHUB_ENV instead. TOFU_VERSION
# picks the release (default below); the download is checked against the
# release's SHA256SUMS.
set -euo pipefail

version="${TOFU_VERSION:-1.13.12}"
dir="${TOFU_DIR:-${RUNNER_TEMP:-/tmp}/opentofu}/${version}"
mkdir -p "$dir"

case "$(uname -m)" in
  x86_64) arch=amd64 ;;
  aarch64 | arm64) arch=arm64 ;;
  *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
os="$(uname -s | tr '[:upper:]' '[:lower:]')"

if [ ! -x "$dir/tofu" ]; then
  archive="tofu_${version}_${os}_${arch}.tar.gz"
  base="https://github.com/opentofu/opentofu/releases/download/v${version}"
  curl -fsSL --retry 5 --retry-all-errors -o "$dir/$archive" "$base/$archive"
  curl -fsSL --retry 5 --retry-all-errors -o "$dir/SHA256SUMS" "$base/tofu_${version}_SHA256SUMS"
  (cd "$dir" && grep " $archive\$" SHA256SUMS | sha256sum -c - >&2)
  tar -xzf "$dir/$archive" -C "$dir" tofu
fi

if [ -n "${GITHUB_ENV:-}" ]; then
  echo "BUCKLE_TOFU=$dir/tofu" >> "$GITHUB_ENV"
else
  echo "export BUCKLE_TOFU=$dir/tofu"
fi
