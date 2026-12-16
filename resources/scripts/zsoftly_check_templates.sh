#!/usr/bin/env bash
# Fails when the embedded template copies differ from what their sources produce (CORP-543).
# gzip output bytes differ between gzip builds, so .gz files are compared by their content.
set -euo pipefail
cd "$(dirname "$0")/../.."
resources/scripts/zsoftly_regenerate_templates.sh
status=0
while IFS= read -r file; do
    case "$file" in
    *.gz)
        if ! cmp -s <(git show "HEAD:$file" | gzip -dc) <(gzip -dc "$file"); then
            echo "::error::$file content differs from its source"
            status=1
        fi
        ;;
    *)
        echo "::error::$file differs from its source"
        status=1
        ;;
    esac
done < <(git diff --name-only -- resources/html-templates)
git checkout -- resources/html-templates
exit "$status"
