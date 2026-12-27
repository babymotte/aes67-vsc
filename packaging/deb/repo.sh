#!/bin/bash
# Creates a signed apt repository from Debian packages, as static files for any web server.
# Usage: APT_SIGNING_KEY=<armored private key without passphrase> repo.sh DEB_DIR OUT_DIR
# Needs apt-ftparchive (apt-utils) and gpg.

set -eo pipefail

DEBS="$1"
OUT="$2"
SUITE=stable
COMPONENT=main
ARCHS="amd64 arm64"
if [ -z "$OUT" ] || ! ls "$DEBS"/*.deb >/dev/null; then
	echo "Usage: $0 DEB_DIR OUT_DIR" >&2
	exit 1
fi
if [ -z "$APT_SIGNING_KEY" ]; then
	echo "APT_SIGNING_KEY is empty; see packaging/README.md for how to create the key" >&2
	exit 1
fi
if [ -e "$OUT" ]; then
	echo "$OUT exists already" >&2
	exit 1
fi

GNUPGHOME=$(mktemp -d)
export GNUPGHOME
trap 'gpgconf --kill all; rm -r "$GNUPGHOME"' EXIT
gpg --batch --quiet --import <<<"$APT_SIGNING_KEY"
KEY=$(gpg --batch --list-secret-keys --with-colons | awk -F: '$1 == "fpr" { print $10; exit }')
if [ -z "$KEY" ]; then
	echo "APT_SIGNING_KEY contains no private key" >&2
	exit 1
fi
if ! gpg --batch --pinentry-mode error --local-user "$KEY" --sign </dev/null >/dev/null 2>&1; then
	echo "Can't sign with key $KEY. It probably has a passphrase; the key must not have one, see packaging/README.md" >&2
	exit 1
fi

mkdir -p "$OUT/pool/$COMPONENT"
cp "$DEBS"/*.deb "$OUT/pool/$COMPONENT/"
gpg --batch --armor --export "$KEY" >"$OUT/key.asc"

cd "$OUT"
for arch in $ARCHS; do
	dir="dists/$SUITE/$COMPONENT/binary-$arch"
	mkdir -p "$dir"
	# includes the packages for all architectures
	apt-ftparchive --arch "$arch" packages "pool/$COMPONENT" >"$dir/Packages"
	gzip -9kn "$dir/Packages"
	# With these, apt never combines a new Release file with an old index from a cache. It asks for
	# the strongest hash in the Release file.
	for hash in SHA256 SHA512; do
		mkdir -p "$dir/by-hash/$hash"
		for index in "$dir/Packages" "$dir/Packages.gz"; do
			cp "$index" "$dir/by-hash/$hash/$("${hash,,}sum" "$index" | cut -d' ' -f1)"
		done
	done
done

release=$(mktemp -p "$GNUPGHOME")
apt-ftparchive \
	-o APT::FTPArchive::Release::Origin=aes67-vsc \
	-o APT::FTPArchive::Release::Label="AES67 virtual sound card" \
	-o APT::FTPArchive::Release::Suite="$SUITE" \
	-o APT::FTPArchive::Release::Codename="$SUITE" \
	-o APT::FTPArchive::Release::Architectures="$ARCHS" \
	-o APT::FTPArchive::Release::Components="$COMPONENT" \
	-o APT::FTPArchive::Release::Acquire-By-Hash=yes \
	-o APT::FTPArchive::Release::Patterns::="*/Packages" \
	-o APT::FTPArchive::Release::Patterns::="*/Packages.gz" \
	release "dists/$SUITE" >"$release"
install -m644 "$release" "dists/$SUITE/Release"
gpg --batch --local-user "$KEY" --clearsign --output "dists/$SUITE/InRelease" "dists/$SUITE/Release"
gpg --batch --local-user "$KEY" --armor --detach-sign --output "dists/$SUITE/Release.gpg" "dists/$SUITE/Release"

cat >index.html <<HTML
<!DOCTYPE html>
<html lang="en">
<meta charset="utf-8">
<title>AES67 VSC apt repository</title>
<p>This is the apt repository of the
<a href="https://github.com/babymotte/aes67-vsc#installing-alsa-mode-on-debian-and-ubuntu">AES67 virtual sound card</a>.
The link explains how to add it.</p>
<p>Signing key: <a href="key.asc">key.asc</a>, fingerprint <code>$KEY</code></p>
</html>
HTML
echo "Created the repository in $OUT, signed with $KEY"
