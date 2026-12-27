#!/bin/bash
# Assembles the AUR packages for a release in target/aur, one directory per package with everything
# its AUR git repository contains, including checksums and .SRCINFO. Publishes nothing.
# Usage: packaging/aur/prepare.sh [VERSION]    e.g. 5.0.4; default: the version in the PKGBUILD
#
# The versions and checksums are written to the PKGBUILDs in this directory too. Increase pkgrel by
# hand when only the packaging changed. Needs makepkg.

set -e

HERE="$(dirname "$(readlink -f "$0")")"
OUT="$HERE/../../target/aur"
URL="https://github.com/babymotte/aes67-vsc"
APP="$HERE/aes67-alsa-vsc-bin/PKGBUILD"
MODULE="$HERE/snd-aes67vsc-dkms/PKGBUILD"

value() { sed -n "s/^$2=//p" "$1"; }
sum() { sha256sum "$1" | cut -d' ' -f1; }

old_version=$(value "$APP" pkgver)
version="${1:-$old_version}"
version="${version#v}"

tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT

echo "Downloading release $version"
pids=()
for arch in x86_64 aarch64; do
	curl -fsSL -o "$tmp/$arch" "$URL/releases/download/v$version/aes67-rs-alsa-vsc-v$version-$arch-unknown-linux-gnu.tar.gz" &
	pids+=($!)
done
curl -fsSL -o "$tmp/source" "$URL/archive/refs/tags/v$version.tar.gz" &
pids+=($!)
# wait for all of them, also if one fails: they write to the directory that is deleted on exit
failed=0
for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
if [ "$failed" -ne 0 ]; then
	echo "Release $version is incomplete or does not exist; are its archives on GitHub yet?" >&2
	exit 1
fi

# application
[ "$version" = "$old_version" ] || sed -i 's/^pkgrel=.*/pkgrel=1/' "$APP"
local_sums=""
for file in stage.sh package-setup.sh sysusers.conf tmpfiles.conf aes67-ptp4l@.service; do
	local_sums+="${local_sums:+ }'$(sum "$HERE/../alsa/$file")'"
done
sed -i -e "s/^pkgver=.*/pkgver=$version/" \
	-e "s/^sha256sums=.*/sha256sums=($local_sums)/" \
	-e "s/^sha256sums_x86_64=.*/sha256sums_x86_64=('$(sum "$tmp/x86_64")')/" \
	-e "s/^sha256sums_aarch64=.*/sha256sums_aarch64=('$(sum "$tmp/aarch64")')/" "$APP"

# kernel module: a new package only if the module has a new version
tar xzf "$tmp/source" -C "$tmp" "aes67-vsc-$version/snd-aes67vsc"
old_module=$(value "$MODULE" pkgver)
module=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"$/\1/p' "$tmp/aes67-vsc-$version/snd-aes67vsc/dkms.conf")
if [ "$module" != "$old_module" ] || [ "$(value "$MODULE" _release)" = "$version" ]; then
	[ "$module" = "$old_module" ] || sed -i 's/^pkgrel=.*/pkgrel=1/' "$MODULE"
	sed -i -e "s/^pkgver=.*/pkgver=$module/" -e "s/^_release=.*/_release=$version/" \
		-e "s/^sha256sums=.*/sha256sums=('$(sum "$tmp/source")')/" "$MODULE"
else
	# the same version must mean the same source, or users never get the changes
	old_release=$(value "$MODULE" _release)
	curl -fsSL "$URL/archive/refs/tags/v$old_release.tar.gz" | tar xz -C "$tmp" "aes67-vsc-$old_release/snd-aes67vsc"
	for file in aes67vsc.c aes67vsc_uapi.h Kbuild Makefile dkms.conf; do
		if ! cmp -s "$tmp/aes67-vsc-$old_release/snd-aes67vsc/$file" "$tmp/aes67-vsc-$version/snd-aes67vsc/$file"; then
			echo "$file of the kernel module changed since release $old_release, but its version is still $module. Increase it in dkms.conf and aes67vsc.c and make a new release." >&2
			exit 1
		fi
	done
	echo "The kernel module is unchanged since release $old_release"
fi

for package in snd-aes67vsc-dkms aes67-alsa-vsc-bin; do
	mkdir -p "$OUT/$package"
	cp "$HERE/$package"/* "$OUT/$package/"
	if [ "$package" = aes67-alsa-vsc-bin ]; then
		cp "$HERE"/../alsa/* "$OUT/$package/"
	fi
	(cd "$OUT/$package" && makepkg --printsrcinfo >.SRCINFO)
	echo "Prepared target/aur/$package"
done
