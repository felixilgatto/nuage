#!/bin/sh
# Runs flatpak-builder-lint on the manifest, the metainfo and the built repo
# (default: ./repo), and fails on any finding except the ones Nuage accepts
# for v1 (documented in docs/BUILDING.md):
#   finish-args-flatpak-spawn-access     the fusermount3 wrapper
#   finish-args-home-filesystem-access   mount folders chosen under $HOME
#   appstream-screenshots-not-mirrored-in-ostree   Flathub mirrors them
#   appstream-external-screenshot-url               at its own build
# Usage: scripts/flatpak-lint.sh [repo] (LINT="flatpak run --command=flatpak-builder-lint org.flatpak.Builder" locally)
set -eu
repo=${1:-repo}
lint=${LINT:-flatpak-builder-lint}
manifest=build-aux/flatpak/io.github.felixilgatto.Nuage.yml
metainfo=data/io.github.felixilgatto.Nuage.metainfo.xml

# Screenshots are published once merged into main: before that, an image
# that cannot be reached must at least be in data/screenshots/ (and the
# repository's catalogue, which drops unreachable ones, has none).
unpublished=0
if ! appstream_out=$($lint appstream "$metainfo" 2>&1); then
    printf '%s\n' "$appstream_out"
    if printf '%s' "$appstream_out" | grep -E '^[EW]:' | grep -vq 'screenshot-image-not-found'; then
        echo "flatpak-builder-lint appstream: errors" >&2
        exit 1
    fi
    for url in $(grep -o 'https://[^<]*/data/screenshots/[^<]*' "$metainfo"); do
        [ -f "data/screenshots/${url##*/}" ] || { echo "missing screenshot ${url##*/}" >&2; exit 1; }
    done
    echo "Screenshots not published yet (main), present in data/screenshots/: accepted."
    unpublished=1
fi

status=0
check() {
    # The report is on stdout; GLib may write warnings to stderr. No report
    # from a linter that failed is an error, not a clean result.
    failed=0
    out=$($lint "$@") || failed=1
    printf '%s\n' "$out"
    if [ "$failed" = 1 ] && [ -z "$out" ]; then
        echo "flatpak-builder-lint $1: failed without a report" >&2
        status=1
        return
    fi
    printf '%s' "$out" | UNPUBLISHED=$unpublished python3 -c '
import json, os, sys
tolerated = {
    "finish-args-flatpak-spawn-access",
    "finish-args-home-filesystem-access",
    "appstream-screenshots-not-mirrored-in-ostree",
    "appstream-external-screenshot-url",
}
if os.environ.get("UNPUBLISHED") == "1":
    tolerated.add("appstream-missing-screenshots")
text = sys.stdin.read().strip()
report = json.loads(text) if text else {}
left = sorted(set(report.get("errors", [])) - tolerated)
if left:
    sys.exit("flatpak-builder-lint errors: " + ", ".join(left))
' || status=1
}
check manifest "$manifest"
check repo "$repo"
exit $status
