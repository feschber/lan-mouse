#!/usr/bin/env bash
# Build exactly one committed tree, including its recipe. Never install or sign.
set -euo pipefail
if (( $# > 1 )); then
  echo "Usage: $0 [git-revision]" >&2
  exit 2
fi
repo=$(git rev-parse --show-toplevel)
commit=$(git rev-parse --verify --end-of-options "${1:-HEAD}^{commit}")
out="$repo/target/arch/$commit"
mkdir -p -- "$out"
export LAN_MOUSE_REPOSITORY="$repo" PKGDEST="$out" SRCDEST="$out" BUILDDIR="$out" PKGEXT=.pkg.tar.zst
export SOURCE_DATE_EPOCH
SOURCE_DATE_EPOCH=$(git show -s --format=%ct "$commit")
checksum=$(git -c core.abbrev=no archive --format=tar "$commit" | sha256sum)
git show "$commit:contrib/omarchy/arch/PKGBUILD.in" |
  sed -e "s/@COMMIT@/$commit/g" -e "s/@SHA256@/${checksum%% *}/g" > "$out/PKGBUILD"
printf 'Building %s in %s\n' "$commit" "$out"
mise exec rust@stable -- makepkg --dir "$out" --check --cleanbuild --clean --nosign --force --nocolor
for archive in "$out"/lan-mouse-omarchy-*.pkg.tar.zst; do
  checksum=$(sha256sum < "$archive")
  printf '%s  %s\n' "${checksum%% *}" "${archive##*/}" | tee "$archive.sha256"
done
