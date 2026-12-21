#!/bin/sh
# Install Drakon from a GitHub release: https://github.com/kunalkcube/drakon
#
#   curl -fsSL https://raw.githubusercontent.com/kunalkcube/drakon/main/install.sh | sh
#
# Linux and macOS, x86_64 and arm64. On Windows, run it inside WSL2.
#
#   DRAKON_INSTALL_DIR   where the binary goes (default: ~/.local/bin)
#   DRAKON_VERSION       a release tag such as v0.1.0 (default: the latest release)
#   DRAKON_DOWNLOAD_BASE where the archives are, for a mirror (default: the GitHub release)
#
# The archive is checked against the release's SHA256SUMS before anything is installed.

set -eu

repo="kunalkcube/drakon"
dir="${DRAKON_INSTALL_DIR:-$HOME/.local/bin}"
version="${DRAKON_VERSION:-latest}"

say() { printf 'drakon: %s\n' "$*"; }
fail() {
    printf 'drakon: %s\n' "$*" >&2
    exit 1
}

case "$(uname -s)" in
    Linux) os="unknown-linux-gnu" ;;
    Darwin) os="apple-darwin" ;;
    MINGW* | MSYS* | CYGWIN*) fail "native Windows is not supported. Install WSL2 (wsl --install) and run this inside it." ;;
    *) fail "no build for $(uname -s); see https://github.com/$repo#install to build from source." ;;
esac

case "$(uname -m)" in
    x86_64 | amd64) arch="x86_64" ;;
    aarch64 | arm64) arch="aarch64" ;;
    *) fail "no build for $(uname -m); see https://github.com/$repo#install to build from source." ;;
esac

# A shell running under Rosetta on an Apple silicon Mac reports x86_64; the native build is the better one.
if [ "$os" = "apple-darwin" ] && [ "$arch" = "x86_64" ] &&
    [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
    arch="aarch64"
fi
target="$arch-$os"
archive="drakon-$target.tar.gz"

if [ "$version" = "latest" ]; then
    base="https://github.com/$repo/releases/latest/download"
else
    base="https://github.com/$repo/releases/download/$version"
fi
base="${DRAKON_DOWNLOAD_BASE:-$base}"

# Give up on a dead connection soon and try again.
if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --connect-timeout 5 --retry 5 --retry-delay 1 --proto-redir '=https' -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -T 15 -O "$2" "$1"; }
else
    fail "needs curl or wget."
fi

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | awk '{print $1}'; }
else
    fail "needs sha256sum or shasum to check the download."
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' INT TERM

say "downloading $archive ($version)"
fetch "$base/$archive" "$tmp/$archive" || fail "could not download $base/$archive"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || fail "could not download $base/SHA256SUMS"

expected="$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")"
[ -n "$expected" ] || fail "SHA256SUMS lists no $archive."
[ "$(sha256 "$tmp/$archive")" = "$expected" ] || fail "checksum mismatch for $archive; nothing was installed."

tar -xzf "$tmp/$archive" -C "$tmp"
new="$(find "$tmp" -type f -name drakon -perm -u+x | head -n 1)"
[ -n "$new" ] || fail "$archive holds no drakon binary."

# Run it once before it replaces anything: an old glibc or a wrong build fails here, not on first use.
if ! installed="$("$new" --version 2>&1)"; then
    fail "the downloaded drakon does not run here ($installed). Linux builds need glibc 2.35 or newer; see https://github.com/$repo#install to build from source."
fi

mkdir -p "$dir"
# Copy next to the old binary, then rename over it: a running drakon keeps working.
cp "$new" "$dir/.drakon.new"
chmod 755 "$dir/.drakon.new"
mv -f "$dir/.drakon.new" "$dir/drakon"

say "installed $installed to $dir/drakon"
case ":$PATH:" in
    *":$dir:"*) say "run: drakon" ;;
    *) say "$dir is not on your PATH. Add it, then run drakon:  export PATH=\"$dir:\$PATH\"" ;;
esac
