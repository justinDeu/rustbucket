#!/usr/bin/env bash
# Upload files (screenshots) to the project on GitLab and print the Markdown
# that shows each one, for a merge request description or a comment.
#
#   scripts/mr-upload.sh shots/*.png
#
# The host and the project come from the `origin` remote, the token from
# glab (`glab auth login`). GITLAB_TOKEN, GITLAB_HOST and GITLAB_PROJECT
# override them.
set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: $0 <file>..." >&2
  exit 2
fi

remote=$(git remote get-url origin)
# git@host:group/project.git or https://host/group/project.git
host=${GITLAB_HOST:-$(printf '%s\n' "$remote" | sed -E 's#^(ssh://)?([^@/]+@)?(https?://)?([^:/]+)[:/].*#\4#')}
project=${GITLAB_PROJECT:-$(printf '%s\n' "$remote" | sed -E 's#^.*[:/]([^/]+/[^/]+)$#\1#; s#\.git$##')}
token=${GITLAB_TOKEN:-$(glab config get token --host "$host")}
encoded=${project//\//%2F}

for file in "$@"; do
  [ -f "$file" ] || { echo "$0: no such file: $file" >&2; exit 1; }
  # Keep the access token out of the curl command line.
  printf 'PRIVATE-TOKEN: %s\n' "$token" | curl --silent --show-error --fail --header @- \
    --form "file=@$file" \
    "https://$host/api/v4/projects/$encoded/uploads" | jq -r '.markdown'
done
