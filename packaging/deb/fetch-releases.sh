#!/bin/bash
# Downloads the Debian packages for the apt repository from the GitHub releases.
# Usage: fetch-releases.sh OUT_DIR [COUNT]
#   COUNT  how many of the newest releases to take the application from, default 10
# Needs gh, and GH_TOKEN in CI. Drafts and prereleases are ignored.
#
# Every release contains the module's package, usually with an unchanged version but not byte for
# byte the same file. A published version must never change, so the first release that has a version
# provides it.

set -eo pipefail

OUT="$1"
COUNT="${2:-10}"
REPO="${GITHUB_REPOSITORY:-babymotte/aes67-vsc}"
if [ -z "$OUT" ]; then
	echo "Usage: $0 OUT_DIR [COUNT]" >&2
	exit 1
fi
mkdir -p "$OUT"

tags=$(gh api "repos/$REPO/releases" --paginate --jq '
	.[] | select((.draft or .prerelease) | not)
	| select(any(.assets[]; .name | endswith(".deb"))) | .tag_name' | sort -V)
if [ -z "$tags" ]; then
	echo "No release of $REPO contains Debian packages yet" >&2
	exit 1
fi

# oldest first: --skip-existing keeps the first file of a name
for tag in $tags; do
	gh release download "$tag" -R "$REPO" -D "$OUT" --skip-existing -p 'snd-aes67vsc-dkms_*.deb'
done
for tag in $(tail -n "$COUNT" <<<"$tags"); do
	gh release download "$tag" -R "$REPO" -D "$OUT" --skip-existing -p 'aes67-alsa-vsc_*.deb'
done
ls -l "$OUT"
