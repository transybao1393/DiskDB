#!/usr/bin/env bash
# Package a built server binary as a release archive.
#
#   scripts/release/package.sh BINARY NAME [OUTPUT_DIR]
#
# Writes OUTPUT_DIR/NAME.tar.gz (default OUTPUT_DIR: dist) holding the
# directory NAME with the binary, LICENSE, README.md and CHANGELOG.md, and
# OUTPUT_DIR/NAME.tar.gz.sha256 in the format `sha256sum -c` reads.
# NAME is, for example, diskdb-3.0.0-linux-x86_64.

set -eu

if [ $# -lt 2 ]; then
    echo "usage: $0 BINARY NAME [OUTPUT_DIR]" >&2
    exit 2
fi
binary=$1
name=$2
out=${3:-dist}
root=$(cd "$(dirname "$0")/../.." && pwd)

[ -x "$binary" ] || { echo "package: $binary is not an executable file" >&2; exit 1; }

mkdir -p "$out"
out=$(cd "$out" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir "$stage/$name"
cp "$binary" "$stage/$name/diskdb"
chmod 0755 "$stage/$name/diskdb"
cp "$root/LICENSE" "$root/README.md" "$root/CHANGELOG.md" "$stage/$name/"

tar -czf "$out/$name.tar.gz" -C "$stage" "$name"

cd "$out"
if command -v sha256sum >/dev/null; then
    sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
else
    shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256"
fi
echo "$out/$name.tar.gz"
