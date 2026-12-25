#!/bin/sh
# Publishes a version: scripts/release.sh 0.2.0
set -eu
cd "$(dirname "$0")/.."
version=${1:?usage: scripts/release.sh <version>}
git diff --quiet HEAD || { echo "commit your changes first" >&2; exit 1; }

old=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
if [ "$version" != "$old" ]; then
  sed -i "s/^version = \"$old\"/version = \"$version\"/" Cargo.toml
  sed -i "s/$old/$version/" custom_components/ebo_rs/manifest.json
  cargo update --workspace --offline
  git commit --all --message "chore: release $version"
fi
git tag "v$version"
git push origin HEAD "v$version"
