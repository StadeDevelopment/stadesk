#!/usr/bin/env bash
set -euo pipefail

core_repository="https://github.com/StadeDevelopment/stade-core.git"
core_tag="v27.0.0"
core_tree="81c49e40b64ea2940d5a33cfa760cb4e4cd9da48"
destination="$(cd "$(dirname "$0")/../../.." && pwd)/stade-core"

if [ -e "$destination" ]; then
  echo "::error::$destination already exists; refusing to reuse an unverified Stade Core checkout"
  exit 1
fi

git init --quiet "$destination"
git -C "$destination" fetch --quiet --depth 1 "$core_repository" "refs/tags/$core_tag:refs/tags/$core_tag"
git -C "$destination" checkout --quiet --detach "refs/tags/$core_tag"

actual_tree="$(git -C "$destination" rev-parse "HEAD^{tree}")"
if [ "$actual_tree" != "$core_tree" ]; then
  echo "::error::Stade Core $core_tag has tree $actual_tree, expected the frozen tree $core_tree"
  exit 1
fi
if [ -n "$(git -C "$destination" status --porcelain --ignored)" ]; then
  echo "::error::Stade Core checkout is not clean"
  exit 1
fi
echo "Stade Core $core_tag verified at tree $core_tree ($(git -C "$destination" rev-parse HEAD))"
