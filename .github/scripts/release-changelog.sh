#!/usr/bin/env bash
# Move curated notes into the versioned section on a release-plz PR.
set -euo pipefail

version=${1:?expected release version}
release_date=${2:?expected release date}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]
[[ "$release_date" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]]

awk -v heading="## [$version]" -v date="$release_date" '
  { lines[NR] = $0 }
  /^## \[Unreleased\]$/ { unreleased = NR; count++ }
  index($0, heading) == 1 { released = 1 }
  END {
    if (!released && count != 1) {
      print "Expected exactly one ## [Unreleased] heading" > "/dev/stderr"
      exit 1
    }
    for (i = 1; i <= NR; i++) {
      print lines[i]
      if (!released && i == unreleased) printf "\n%s - %s\n", heading, date
    }
  }
'
