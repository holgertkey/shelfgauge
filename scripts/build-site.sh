#!/bin/sh
# Builds the project's page and the User Guide into one static site, as published at
# https://shelfgauge.org by .github/workflows/pages.yml:
#
#   /          site/ (the page, its styles, 404.html, robots.txt)
#   /favicon.svg, /images/, /fonts/
#              copied from assets/icon.svg, docs/book/src/images/ (only the pictures
#              the page names) and assets/fonts/inter/, so git holds them once
#   /images/dark/
#              site/images/dark/: the same pictures in the dark theme, only for the page
#              (.debug/TESTS/book_shots.mjs with SHOT_DARK=1)
#   /guide/    the User Guide, built by mdBook from docs/book/
#
# Usage: scripts/build-site.sh [OUT]   (OUT defaults to target/site; it is replaced)
# Needs mdbook (0.5.4, as in the workflow) on PATH. Run from anywhere. To look at the
# result: python3 -m http.server -d target/site 8000
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$root/target/site}
case $out in
    /*) ;;
    *) out=$(pwd)/$out ;;
esac

rm -rf "$out"
mkdir -p "$out/images" "$out/fonts"

cp "$root"/site/*.html "$root"/site/*.css "$root"/site/robots.txt "$out/"
cp "$root/assets/icon.svg" "$out/favicon.svg"
cp -R "$root/site/images/." "$out/images/"

pictures=$(grep -oh 'images/[a-z0-9-]*\.png' "$root"/site/*.html | sort -u)
for picture in $pictures; do
    cp "$root/docs/book/src/$picture" "$out/$picture"
done

for font in Inter-Regular.woff2 Inter-Bold.woff2 OFL.txt; do
    cp "$root/assets/fonts/inter/$font" "$out/fonts/"
done

mdbook build "$root/docs/book" --dest-dir "$out/guide"

echo "build-site: $out"
