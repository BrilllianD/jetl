#!/usr/bin/env bash
# Check a release tag against Cargo.toml and print its CHANGELOG.md section.
set -euo pipefail

usage() {
    cat <<'EOF2'
Usage: scripts/release-check.sh TAG

Fails unless TAG is "v" plus the [package] version of Cargo.toml. On success
prints that version's CHANGELOG.md section (the lines after its "## [<version>]"
header, up to the next "## " header, blank edges trimmed) on stdout.

Options:
  -h, --help  show this help
EOF2
}

die() {
    echo "release-check.sh: error: $*" >&2
    exit 1
}

if [[ $# -eq 1 && ( "$1" == "-h" || "$1" == "--help" ) ]]; then
    usage
    exit 0
fi
if [[ $# -ne 1 || "$1" == -* ]]; then
    usage >&2
    exit 2
fi
tag="$1"

repo="$(CDPATH='' cd -- "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"

# Version from the [package] table of Cargo.toml (same expression as package.sh).
version="$(sed -n '/^\[package\]/,/^\[/{s/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p}' Cargo.toml | head -n1)"
[[ -n "$version" ]] || die "could not read the package version from Cargo.toml"

[[ "$tag" == "v$version" ]] || die "tag $tag does not match Cargo.toml version $version (expected v$version)"

notes="$(awk -v hdr="## [$version]" '
    !on && ($0 == hdr || index($0, hdr " ") == 1) { on = 1; next }
    on && /^## / { exit }
    on {
        lines[++n] = $0
        if ($0 ~ /[^[:space:]]/) { if (!first) first = n; last = n }
    }
    END { for (i = first; first && i <= last; i++) print lines[i] }
' CHANGELOG.md)"
[[ -n "$notes" ]] || die "CHANGELOG.md has no section for $version"
printf '%s\n' "$notes"
