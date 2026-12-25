#!/bin/sh
# Temporary for #30. Remove this step when both consumers use the public beta.
set -eu
umask 022
revision=a380c6d60993ede6020eec12d784e960097ddaad
digest=ad4f85cd51d2fefc505dab51f1f3082106b38e55996532fe7eb34491a3666e96
file="packages/client/vendor/docouno-unica-0.1.0-dev.$(printf '%.12s' "$digest").tgz"

verify() {
  printf '%s  %s\n' "$digest" "$1" | sha256sum --check --status
}
if [ -f "$file" ] && verify "$file"; then
  exit 0
fi

mkdir -p .artifacts/unica
work=$(mktemp -d .artifacts/unica/build.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM
repo=${UNICA_REPOSITORY:-https://github.com/docouno/unica.git}
git init --quiet "$work"
git -C "$work" fetch --quiet --depth=1 --no-tags "$repo" "$revision"
git -C "$work" checkout --quiet --detach "$revision"
# Leave the caller's app selector and expected manifest in the parent checkout.
unset MAKEFLAGS MAKEOVERRIDES MFLAGS DEVKIT_EXPECTED_MANIFEST
make -C "$work" setup package=ui
make -C "$work" package package=ui
archive="$work/packages/ui/release/docouno-unica-0.1.0.tgz"
if ! verify "$archive"; then
  echo "Unexpected Unica package digest for $revision" >&2
  exit 1
fi
mv "$archive" "$file"
