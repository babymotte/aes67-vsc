#!/bin/bash
# Builds the module with DKMS for every kernel whose headers are installed, without installing or
# loading it. Used by CI in containers of several distributions; needs root and leaves the module
# registered with DKMS, so do not run it on a machine that uses the module.

cd "$(dirname "$0")" || exit $?

NAME="snd-aes67vsc"
VERSION=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"$/\1/p' dkms.conf)
if ! grep -q "MODULE_VERSION(\"$VERSION\")" aes67vsc.c; then
	echo "PACKAGE_VERSION in dkms.conf ($VERSION) differs from MODULE_VERSION in aes67vsc.c." >&2
	exit 1
fi

mkdir -p "/usr/src/$NAME-$VERSION" || exit $?
cp aes67vsc.c aes67vsc_uapi.h Kbuild Makefile dkms.conf "/usr/src/$NAME-$VERSION" || exit $?
dkms add -m "$NAME" -v "$VERSION" || exit $?

built=0
failed=0
for build in /lib/modules/*/build; do
	[ -e "$build/Makefile" ] || continue
	kernel=$(basename "$(dirname "$build")")
	echo "=== kernel $kernel"
	if dkms build -m "$NAME" -v "$VERSION" -k "$kernel"; then
		built=$((built + 1))
	else
		failed=$((failed + 1))
		cat "/var/lib/dkms/$NAME/$VERSION/build/make.log" 2>/dev/null
	fi
done

echo "Built for $built kernel(s), failed for $failed"
[ "$built" -gt 0 ] && [ "$failed" -eq 0 ]
