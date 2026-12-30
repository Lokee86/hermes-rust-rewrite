#!/usr/bin/env bash
# Run the real decision against GitHub event/API fixtures without credentials.
set -euo pipefail
cd "$(dirname "$0")"
fixtures=$(mktemp -d)
trap 'rm -rf "$fixtures"' EXIT
export fixtures PATH="$fixtures:$PATH" GITHUB_EVENT_PATH="$fixtures/event"
export GITHUB_EVENT_NAME=pull_request GITHUB_REPOSITORY=org/repo
export GITHUB_ACTOR=maintainer GITHUB_ACTOR_ID=42
sha=0123456789abcdef0123456789abcdef01234567

cat > "$fixtures/gh" <<'MOCK'
#!/usr/bin/env bash
set -eu
case "$*" in
  'api repos/org/repo/collaborators/maintainer/permission') cat "$fixtures/role" ;;
  'api --paginate --slurp repos/org/repo/issues/7/comments?per_page=100') cat "$fixtures/comments" ;;
  'api repos/org/repo/pulls/7') cat "$fixtures/pull" ;;
  *) echo "Unexpected request" >&2; exit 1 ;;
esac
MOCK
chmod +x "$fixtures/gh"

jq -n --arg sha "$sha" '{
    action:"labeled", label:{name:"run-ci"}, sender:{type:"User",id:42},
    pull_request:{number:7,head:{sha:$sha},base:{repo:{full_name:"org/repo"}},
                  labels:[{name:"skip-macos"}]}
}' > "$fixtures/event"
jq '.pull_request + {state:"open"}' "$fixtures/event" > "$fixtures/pull"
echo '{"user":{"id":42},"role_name":"maintain"}' > "$fixtures/role"
jq -n --arg sha "$sha" '[[{user:{type:"User",id:1},id:3,body:"unrelated"}],
   [{id:18,user:{type:"User",id:42},created_at:"now",updated_at:"now",
     body:("/skip-macos " + $sha + "\r\n\r\nReason: Hosted Macs unavailable\r\nLocal macOS tests passed: cargo test (42 passed)")}]]' > "$fixtures/comments"

# Change one response per case, keeping all other checks valid.
check() {
    local file=$1 filter=$2 want=$3 actual
    cp "$fixtures/$file" "$fixtures/original"
    jq "$filter" "$fixtures/original" > "$fixtures/$file"
    if ! actual=$(bash macos-waiver.sh); then actual=denied; fi
    mv "$fixtures/original" "$fixtures/$file"
    if [[ "$actual" != "$want" ]]; then
        echo "Unexpected decision for $file $filter (wanted $want, got $actual)" >&2
        exit 1
    fi
}

check role '.' 18
check role '.role_name = "admin"' 18
for role in write triage read none; do
    check role ".role_name = \"$role\"" denied
done
check role '.user.id = 43' denied
check event '.sender.id = 43' denied
check event '.sender.type = "Bot"' denied
check event '.label.name = "skip-macos"' denied
check event '.action = "synchronize"' denied
check event '.pull_request.labels = []' denied
check event '.pull_request.base.repo.full_name = "other/repo"' denied
check pull '.head.sha = "later"' denied
check pull '.labels = []' denied
check pull '.state = "closed"' denied
check comments '[]' denied
check comments '.[1][0].user.id = 43' denied
check comments '.[1][0].updated_at = "later"' denied
check comments '.[1][0].body |= sub("01234567"; "deadbeef")' denied
check comments '.[1][0].body |= sub("Hosted Macs unavailable"; "  ")' denied
check comments '.[1][0].body |= split("Local macOS")[0]' denied
check comments '.[1][0].body |= sub("cargo test "; "")' denied
check comments '.[1][0].body |= sub("42 passed"; "0 passed")' denied
check comments '.[1][0].body |= sub("42 passed"; "1 failed")' denied
check comments '.[1][0].body |= split(" (42")[0]' denied
check comments '.[1][0].body += "\nextra output"' denied
for event in push workflow_dispatch; do
    export GITHUB_EVENT_NAME=$event
    check role '.' denied
done
export GITHUB_EVENT_NAME=pull_request
printf '#!/bin/sh\nexit 1\n' > "$fixtures/gh"
check role '.' denied
echo 'macOS waiver policy tests passed'
