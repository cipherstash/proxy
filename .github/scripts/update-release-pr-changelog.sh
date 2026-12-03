#!/usr/bin/env bash
set -euo pipefail

pr=$(jq -er '.number' <<<"$RELEASE_PR")
version=$(jq -er '.releases[] | select(.package_name == "cipherstash-proxy") | .version' <<<"$RELEASE_PR")
branch=$(jq -er '.head_branch' <<<"$RELEASE_PR")
head=$(gh pr view "$pr" --repo "$GITHUB_REPOSITORY" --json headRefOid --jq .headRefOid)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gh api "repos/$GITHUB_REPOSITORY/contents/Cargo.toml?ref=$head" --jq .content |
  base64 --decode > "$tmp/Cargo.toml"
gh api "repos/$GITHUB_REPOSITORY/contents/CHANGELOG.md?ref=$head" --jq .content |
  base64 --decode > "$tmp/original"
bash .github/scripts/release-changelog.sh "$version" "$(date -u +%F)" \
  < "$tmp/original" > "$tmp/CHANGELOG.md"
metadata="$PWD/.github/scripts/release-metadata.sh"
(cd "$tmp" && bash "$metadata" check "v$version")
if cmp -s "$tmp/original" "$tmp/CHANGELOG.md"; then
  exit 0
fi

jq -n --arg repo "$GITHUB_REPOSITORY" --arg branch "$branch" \
  --arg head "$head" --arg version "$version" --rawfile changelog "$tmp/CHANGELOG.md" '
  {
    query: "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
    variables: {input: {
      branch: {repositoryNameWithOwner: $repo, branchName: $branch},
      expectedHeadOid: $head,
      message: {headline: ("docs(changelog): record Proxy " + $version + " release notes")},
      fileChanges: {additions: [{path: "CHANGELOG.md", contents: ($changelog | @base64)}]}
    }}
  }
' | gh api graphql --input - --jq '.data.createCommitOnBranch.commit.oid'
