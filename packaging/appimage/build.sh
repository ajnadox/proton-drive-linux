#!/usr/bin/env bash
# Build the AppImage (+ .zsync) with linuxdeploy and its GTK plugin, in the
# layout Gear Lever and Haul integrate and update: a type 2 AppImage with a
# top-level desktop file and icon, X-AppImage-Version, and embedded
# `gh-releases-zsync` update information pointing at this repository's latest
# GitHub release.
#
# usage: packaging/appimage/build.sh <binary dir> <version> <output dir> [package]
#   e.g. packaging/appimage/build.sh target/release 4.3.1 .
# <package> is proton-drive-linux (the default) or axion-drive-linux, as for
# packaging/tarball/build.sh. Run on the base whose libraries the AppImage
# should bundle (the release packs it on Debian 13, whose GTK the stylesheet
# needs; see the appimage job in .github/workflows/release.yml), with
# WebKitGTK 6 and zsyncmake (the zsync package) installed.
# The architecture is the build host's (uname -m), x86_64 or aarch64.
# Writes <output dir>/<package>-<version>-<arch>.AppImage and its .zsync and
# prints the AppImage's path.
set -euo pipefail

if [ $# -lt 3 ] || [ $# -gt 4 ]; then
  echo "usage: $0 <binary dir> <version> <output dir> [package]" >&2
  exit 2
fi
bin_dir="$(realpath "$1")"
version="$2"
out="$(realpath -m "$3")"
package="${4:-proton-drive-linux}"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# The release this AppImage updates from. On GitHub Actions it is the
# repository the workflow runs in, so a fork's AppImages update from the fork.
gh_repo="${GITHUB_REPOSITORY:-narrrl/proton-drive-linux}"
id=io.narl.proton-drive-linux
arch="$(uname -m)"

# The pinned appimagetool does not bundle zsyncmake, which writes the .zsync.
command -v zsyncmake >/dev/null || {
  echo "error: zsyncmake not found; install zsync" >&2
  exit 1
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
tools="$work/tools"
app="$work/AppDir"
mkdir -p "$tools" "$out"
# linuxdeploy is itself an AppImage; this runs it without FUSE (containers).
export APPIMAGE_EXTRACT_AND_RUN=1

# Pinned releases (the GTK plugin has none, so a commit), checked against
# their SHA-256 sums, so that a new upstream build cannot change or break a
# release. To update one, change its URL and sum together.
dl() {
  curl -fsSL --retry 3 -o "$tools/$1" "$2"
  echo "$3  $tools/$1" | sha256sum -c --quiet - || {
    echo "error: $1 does not match its pinned SHA-256 sum" >&2
    exit 1
  }
  chmod +x "$tools/$1"
}
case "$arch" in
  x86_64)
    linuxdeploy_sum=c20cd71e3a4e3b80c3483cef793cda3f4e990aca14014d23c544ca3ce1270b4d
    plugin_sum=992d502a248e14ab185448ddf6f6e7d25558cb84d4623c354c3af350c25fccb3
    ;;
  aarch64)
    linuxdeploy_sum=620095110d693282b8ebeb244a95b5e911cf8f65f76c88b4b47d16ae6346fcff
    plugin_sum=83c292149274965a865dcd44c135cfca8ba28c6b7de3eb628d4b8b5f248af17c
    ;;
  *)
    echo "error: no AppImage tools pinned for $arch" >&2
    exit 1
    ;;
esac
dl "linuxdeploy-$arch.AppImage" \
  "https://github.com/linuxdeploy/linuxdeploy/releases/download/1-alpha-20251107-1/linuxdeploy-$arch.AppImage" \
  "$linuxdeploy_sum"
dl "linuxdeploy-plugin-appimage-$arch.AppImage" \
  "https://github.com/linuxdeploy/linuxdeploy-plugin-appimage/releases/download/1-alpha-20250213-1/linuxdeploy-plugin-appimage-$arch.AppImage" \
  "$plugin_sum"
dl linuxdeploy-plugin-gtk.sh \
  https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/7a3fbc31a9e5075073ff8790f26effbac5f84453/linuxdeploy-plugin-gtk.sh \
  b0f4cbc684a0103a9651f0955b635eaea0096b3a66c0f5a2c2aa337960375171
export PATH="$tools:$PATH"

# The same tree the packages install, under usr/.
for exe in pdfs pdfs-app pdfs-tray pdfs-prompt; do
  install -Dm755 "$bin_dir/$exe" "$app/usr/bin/$exe"
done
install -Dm644 "$repo/packaging/$id.desktop" "$app/usr/share/applications/$id.desktop"
# Gear Lever and Haul show X-AppImage-Version as the installed version.
printf 'X-AppImage-Version=%s\n' "$version" >> "$app/usr/share/applications/$id.desktop"
install -Dm644 "$repo/packaging/$id.svg" "$app/usr/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 -t "$app/usr/share/icons/hicolor/scalable/status" "$repo"/crates/pdfs-gui/resources/icons/tray/*.svg
"$repo/scripts/fetch-basemap.sh"
install -Dm644 "$repo/data/basemap-v1.pmtiles" "$app/usr/share/proton-drive-linux/basemap-v1.pmtiles"
"$repo/po/build.sh" "$app/usr/share/locale"
install -Dm644 "$repo/LICENSE" "$app/usr/share/licenses/proton-drive-linux/LICENSE"
# Gear Lever or Haul updates the AppImage, so the app's own update check stays
# quiet (crates/pdfs-core/src/update.rs).
install -Dm644 /dev/null "$app/usr/share/proton-drive-linux/managed-updates"

# WebKitGTK starts WebKitNetworkProcess and WebKitWebProcess from the absolute
# directory it was built with. Ship them, then point the library at the same
# directory relative to $APPDIR/usr (an equal-length byte patch below), where
# the AppRun runs the windowed programs.
webkit_dir="$(pkg-config --variable=libdir webkitgtk-6.0)/webkitgtk-6.0"
[ -x "$webkit_dir/WebKitNetworkProcess" ] && [ -x "$webkit_dir/WebKitWebProcess" ] || {
  echo "error: no WebKitGTK 6 helper processes in $webkit_dir" >&2
  exit 1
}
webkit_rel="${webkit_dir#/usr/}"
mkdir -p "$app/usr/$(dirname "$webkit_rel")"
cp -a "$webkit_dir" "$app/usr/$webkit_rel"
rm -f "$app/usr/$webkit_rel/MiniBrowser"

# Bundle the libraries. Packing comes after the patch below, so that it packs
# the patched copy of libwebkitgtk.
(
  cd "$work"
  DEPLOY_GTK_VERSION=4 "linuxdeploy-$arch.AppImage" --appdir "$app" \
    -e "$app/usr/bin/pdfs" -e "$app/usr/bin/pdfs-app" \
    -e "$app/usr/bin/pdfs-tray" -e "$app/usr/bin/pdfs-prompt" \
    --deploy-deps-only "$app/usr/$webkit_rel" \
    -d "$app/usr/share/applications/$id.desktop" \
    -i "$app/usr/share/icons/hicolor/scalable/apps/$id.svg" \
    --custom-apprun "$repo/packaging/appimage/AppRun" \
    --plugin gtk
)

lib="$(find "$app/usr/lib" -maxdepth 1 -name 'libwebkitgtk-6.0.so*' -type f | head -n1)"
[ -n "$lib" ] || { echo "error: linuxdeploy did not bundle libwebkitgtk-6.0" >&2; exit 1; }
# /usr -> ././ keeps the length, so the binary stays valid.
grep -qaF "$webkit_dir" "$lib" || { echo "error: $webkit_dir not found in $lib" >&2; exit 1; }
sed -i "s|$webkit_dir|././/$webkit_rel|g" "$lib"
grep -qaF "$webkit_dir" "$lib" && { echo "error: $lib still names $webkit_dir" >&2; exit 1; }
# The helpers find the bundled libraries in usr/lib.
find "$app/usr/$webkit_rel" -type f | while read -r f; do
  if grep -q 'ELF' < <(head -c4 "$f"); then
    rel="$(realpath --relative-to="$(dirname "$f")" "$app/usr/lib")"
    patchelf --set-rpath "\$ORIGIN/$rel" "$f"
  fi
done

# Pack it, with the update information Gear Lever and Haul read
# from the AppImage's .upd_info section to find and zsync newer releases.
name="$package-$version-$arch.AppImage"
export LDAI_UPDATE_INFORMATION="gh-releases-zsync|${gh_repo%%/*}|${gh_repo##*/}|latest|$package-*$arch.AppImage.zsync"
export LDAI_OUTPUT="$name"
export VERSION="$version"
(cd "$work" && "linuxdeploy-plugin-appimage-$arch.AppImage" --appdir "$app")

mv -f "$work/$name" "$work/$name.zsync" "$out/"
echo "$out/$name"
