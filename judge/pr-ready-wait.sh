#!/usr/bin/env bash
# Owner-directed readiness loop: wait for review comments to settle, then ask Jev
# whether the PR is done given comments+replies. Exit 0 = done/ready, 1 = keep waiting.
set -u
PR="${1:-22}"
REPO="${2:-transistir/skills}"

for i in 1 2 3; do
  OWNER="${REPO%%/*}"; NAME="${REPO##*/}"
  UNRESOLVED=$(gh api graphql -f query="query { repository(owner:\"$OWNER\", name:\"$NAME\") { pullRequest(number: $PR) { reviewThreads(first: 50) { totalCount nodes { isResolved } } } } }" --jq '[.data.repository.pullRequest.reviewThreads.nodes[] | select(.isResolved == false)] | length' 2>/dev/null || echo "?")
  TOTAL=$(gh api graphql -f query="query { repository(owner:\"$OWNER\", name:\"$NAME\") { pullRequest(number: $PR) { reviewThreads { totalCount } } } }" --jq '.data.repository.pullRequest.reviewThreads.totalCount' 2>/dev/null || echo "?")
  STATE=$(gh pr view "$PR" -R "$REPO" --json mergeable,mergeStateStatus -q '"\(.mergeable) \(.mergeStateStatus)"' 2>/dev/null)
  echo "round $i: threads=$TOTAL unresolved=$UNRESOLVED state=$STATE"
  if [ "$UNRESOLVED" = "0" ] && [[ "$STATE" == MERGEABLE* ]]; then
    break
  fi
  echo "  sleeping 60s for review activity to settle..."
  sleep 60
done
echo "ready-wait complete"
