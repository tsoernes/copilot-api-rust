#!/usr/bin/env bash

set -euo pipefail

repo="tsoernes/copilot-api-rust"
install_dir="${COPILOT_API_RUST_INSTALL_DIR:-$HOME/.local/bin}"
version="${COPILOT_API_RUST_VERSION:-}"

fail() {
  printf 'copilot-api-rust installer: %s\n' "$*" >&2
  exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v tar >/dev/null 2>&1 || fail "tar is required"

case "$(uname -s)" in
  Linux) os="unknown-linux-gnu" ;;
  Darwin) os="apple-darwin" ;;
  *) fail "unsupported operating system: $(uname -s)" ;;
esac

case "$(uname -m)" in
  x86_64 | amd64) arch="x86_64" ;;
  arm64 | aarch64) arch="aarch64" ;;
  *) fail "unsupported architecture: $(uname -m)" ;;
esac

if [ -z "$version" ]; then
  version="$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" \
    | sed -n '1,/tag_name/p' | tail -n 1 | cut -d " " -f 4 | tr -d '",' | sed 's/^v//')"
fi
[ -n "$version" ] || fail "could not determine the latest release version"
asset="copilot-api-rust-v$version-$arch-$os.tar.gz"
base="https://github.com/$repo/releases/download/v$version"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

printf 'Downloading copilot-api-rust v%s for %s-%s...\n' "$version" "$arch" "$os"
curl -fL "$base/$asset" -o "$work/$asset"
curl -fsSL "$base/$asset.sha256" -o "$work/$asset.sha256"

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$work" && sha256sum -c "$asset.sha256")
elif command -v shasum >/dev/null 2>&1; then
  expected="$(awk '{print $1}' "$work/$asset.sha256")"
  actual="$(shasum -a 256 "$work/$asset" | awk '{print $1}')"
  [ "$expected" = "$actual" ] || fail "checksum mismatch"
else
  fail "sha256sum or shasum is required to verify the download"
fi

tar -xzf "$work/$asset" -C "$work"
binary="$work/copilot-api-rust-v$version-$arch-$os/copilot-api-rust"
[ -x "$binary" ] || fail "downloaded archive did not contain the expected binary"

mkdir -p "$install_dir"
install -m 755 "$binary" "$install_dir/copilot-api-rust"
printf 'Installed %s\n' "$install_dir/copilot-api-rust"

if [ "${COPILOT_API_RUST_INSTALL_ONLY:-0}" = "1" ]; then
  exit 0
fi

token_root="${COPILOT_API_HOME:-$HOME/.local/share/copilot-api}"
if [ -z "${COPILOT_API_GITHUB_TOKEN:-}" ] && [ ! -s "$token_root/github_token" ]; then
  "$install_dir/copilot-api-rust" auth
fi

if [ ! -r /dev/tty ]; then
  printf 'Installed, but no terminal is available to launch the monitor.\n' >&2
  printf 'Run: %s monitor\n' "$install_dir/copilot-api-rust" >&2
  exit 0
fi

printf 'Launching the server and terminal monitor...\n'
exec "$install_dir/copilot-api-rust" monitor </dev/tty
