#!/bin/sh
# Installs the latest Wicklet release: curl -fsSL <raw url of this file> | sh
set -eu
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) target=linux-x86_64-musl ;;
  Linux-aarch64 | Linux-arm64) target=linux-aarch64-musl ;;
  Darwin-arm64) target=macos-arm64 ;;
  *) echo "wicklet: no binary for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac
dir="${WICKLET_INSTALL_DIR:-$HOME/.local/bin}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
url="https://github.com/mikedotJS/wicklet/releases/latest/download/wicklet-$target.tar.gz"
curl -fsSL --max-time 300 "$url" -o "$tmp/wicklet.tar.gz"
curl -fsSL --max-time 60 "$url.sha256" -o "$tmp/sum"
(cd "$tmp" && if command -v sha256sum >/dev/null; then sha256sum wicklet.tar.gz; else shasum -a 256 wicklet.tar.gz; fi | cut -d' ' -f1 | grep -qxF "$(cut -d' ' -f1 sum)") ||
  { echo "wicklet: checksum mismatch" >&2; exit 1; }
tar -xzf "$tmp/wicklet.tar.gz" -C "$tmp"
mkdir -p "$dir"
install -m 755 "$tmp/wicklet" "$dir/wicklet"
echo "Installed $dir/wicklet"
case ":$PATH:" in *":$dir:"*) ;; *) echo "Add it to your PATH: export PATH=\"$dir:\$PATH\"" ;; esac
