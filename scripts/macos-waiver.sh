#!/usr/bin/env bash
# Print only the approved comment ID. Any error means no waiver.
set -euo pipefail

[[ "$GITHUB_EVENT_NAME" == pull_request ]] || exit 1
[[ "$GITHUB_ACTOR" =~ ^[a-zA-Z0-9-]+$ && "$GITHUB_ACTOR_ID" =~ ^[1-9][0-9]*$ ]] || exit 1
event="$GITHUB_EVENT_PATH"
jq -e --arg repo "$GITHUB_REPOSITORY" --argjson actor "$GITHUB_ACTOR_ID" '
    .action == "labeled" and .label.name == "run-ci" and
    .sender.type == "User" and .sender.id == $actor and
    .pull_request.base.repo.full_name == $repo and
    any(.pull_request.labels[]; .name == "skip-macos")
' "$event" >/dev/null
number=$(jq -er '.pull_request.number' "$event")
sha=$(jq -er '.pull_request.head.sha' "$event")
[[ "$number" =~ ^[1-9][0-9]*$ && "$sha" =~ ^[a-f0-9]{40}$ ]] || exit 1

# The person requesting CI must also own the approval. Label permissions
# alone (including triage and write) do not confer waiver authority.
repo="repos/$GITHUB_REPOSITORY"
gh api "$repo/collaborators/$GITHUB_ACTOR/permission" |
    jq -e --argjson actor "$GITHUB_ACTOR_ID" '
        .user.id == $actor and (.role_name == "maintain" or .role_name == "admin")
    ' >/dev/null

# Look up this PR only. Never evaluate comment text as shell or copy it
# into workflow outputs. Reject edits, including edits by other maintainers.
comment=$(gh api --paginate --slurp "$repo/issues/$number/comments?per_page=100" |
    jq -er --arg sha "$sha" --argjson actor "$GITHUB_ACTOR_ID" '
        [.[][] | select(.user.id == $actor and .user.type == "User" and (.body | type) == "string" and
                       .created_at != null and .created_at == .updated_at) |
         (.body | gsub("\r"; "") | split("\n") | map(select(test("\\S")))) as $lines |
         select(($lines | length) == 3 and $lines[0] == ("/skip-macos " + $sha) and
                ($lines[1] | test("^Reason: +\\S")) and
                ($lines[2] | test("^Local macOS tests passed: +\\S+ +\\S.* \\([1-9][0-9]* passed\\)$"))) |
         .id] | last
    ')
[[ "$comment" =~ ^[1-9][0-9]*$ ]] || exit 1

# Re-read live state both before allocating the runners and at the final gate.
gh api "$repo/pulls/$number" |
    jq -e --arg sha "$sha" '
        .state == "open" and .head.sha == $sha and
        any(.labels[]; .name == "skip-macos")
    ' >/dev/null
printf '%s\n' "$comment"
