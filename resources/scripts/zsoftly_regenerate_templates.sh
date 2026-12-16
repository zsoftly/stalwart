#!/usr/bin/env bash
#
# Regenerates the copies of resources/html-templates that the binary embeds:
# *.html.min, *.html.min.gz, ui.css.min.gz, ui.js.min.gz and ui.hash.
#
# Stalwart v1.1.1 ships these files but not the step that made them. The HTML
# flags are those of upstream's resources/scripts/minify_html.sh (removed in
# v1.0.0); the CSS, JS and hash steps were matched against upstream's files.
# Run on the v1.1.1 sources, this script reproduces upstream's copies byte for
# byte.
#
# Usage: resources/scripts/zsoftly_regenerate_templates.sh

set -euo pipefail

readonly HTML_MINIFIER="html-minifier-terser@7.2.0"
readonly CSS_MINIFIER="clean-css-cli@5.6.3"
readonly JS_MINIFIER="terser@5.51.4"

cd "$(dirname -- "$0")/../html-templates"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

minify_html() {
    npx -y "$HTML_MINIFIER" \
        --collapse-whitespace \
        --conservative-collapse \
        --remove-comments \
        --minify-css true \
        --minify-js true \
        --decode-entities \
        -o "$2" \
        "$1"
}

npx -y "$CSS_MINIFIER" -o "$work/ui.css.min" ui.css
npx -y "$JS_MINIFIER" ui.js --compress --mangle --format wrap_func_args=true \
    -o "$work/ui.js.terser"
# terser ends its output with a newline that upstream's copy does not have.
perl -pe 'chomp if eof' "$work/ui.js.terser" >"$work/ui.js.min"

gzip -9 -n -c "$work/ui.css.min" >ui.css.min.gz
gzip -9 -n -c "$work/ui.js.min" >ui.js.min.gz

# The pages load /ui-<hash>.css and /ui-<hash>.js, so a new hash busts caches.
hash=$(cat "$work/ui.css.min" "$work/ui.js.min" | shasum -a 256 | cut -c1-12)
printf '%s' "$hash" >ui.hash

for page in calendar-alarm calendar-invite; do
    minify_html "$page.html" "$page.html.min"
done

for page in calendar-rsvp login; do
    sed "s/ui-HASH\./ui-$hash./g" "$page.html" >"$work/$page.html"
    minify_html "$work/$page.html" "$page.html.min"
    gzip -9 -n -c "$page.html.min" >"$page.html.min.gz"
done

echo "ui.hash: $hash"
