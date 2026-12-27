#!/usr/bin/env bash
# Check that a release tag can be released, and print the version.
#
#   scripts/release/check-version.sh TAG
#
# TAG must be `v` followed by the `version` of Cargo.toml (v3.0.0 for
# 3.0.0), Cargo.lock must record the same version for the diskdb package,
# and CHANGELOG.md must have a section `## [<version>]` with text in it.
# Prints the version on standard output.
# Exit status: 0 when all of that holds, 1 otherwise, 2 for bad usage.

set -eu

if [ $# -ne 1 ]; then
    echo "usage: $0 TAG" >&2
    exit 2
fi
tag=$1
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

# The first `version = "..."` line of Cargo.toml is the package's.
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
if [ -z "$version" ]; then
    echo "check-version: no version found in Cargo.toml" >&2
    exit 1
fi
if [ "$tag" != "v$version" ]; then
    echo "check-version: the tag is '$tag' but Cargo.toml says version $version: expected the tag 'v$version'" >&2
    exit 1
fi

locked=$(awk '/^name = "diskdb"$/ { getline; print; exit }' "$root/Cargo.lock" | sed -n 's/^version = "\(.*\)"$/\1/p')
if [ "$locked" != "$version" ]; then
    echo "check-version: Cargo.lock records diskdb ${locked:-(nothing)}, Cargo.toml says $version: run cargo build and commit Cargo.lock" >&2
    exit 1
fi

bash "$here/changelog-section.sh" "$version" "$root/CHANGELOG.md" >/dev/null || {
    echo "check-version: add a section '## [$version] - <date>' to CHANGELOG.md" >&2
    exit 1
}
echo "$version"
