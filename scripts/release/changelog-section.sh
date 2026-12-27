#!/usr/bin/env bash
# Print the body of one release's section of CHANGELOG.md.
#
#   scripts/release/changelog-section.sh VERSION [FILE]
#
# VERSION is the heading text without brackets: 3.0.0, or Unreleased.
# Exit status: 0 when the section exists and is not empty, 1 otherwise.

set -eu

if [ $# -lt 1 ]; then
    echo "usage: $0 VERSION [FILE]" >&2
    exit 2
fi
version=$1
file=${2:-$(cd "$(dirname "$0")/../.." && pwd)/CHANGELOG.md}

# From the line after "## [VERSION]" to the next "## " heading or the link
# definitions at the end of the file.
body=$(awk -v want="## [$version]" '
    found && (/^## / || /^\[[^]]+\]: /) { exit }
    found { print }
    index($0, want) == 1 { found = 1 }
' "$file")

if [ -z "$(printf '%s' "$body" | tr -d '[:space:]')" ]; then
    echo "changelog-section: no section '## [$version]' with text in $file" >&2
    exit 1
fi
printf '%s\n' "$body"
