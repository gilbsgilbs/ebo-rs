#!/bin/sh
# Builds what a release publishes into dist/: the wheels, and the component for HACS.
set -eu
cd "$(dirname "$0")/.."
rm -rf dist

for machine in x86_64 aarch64; do
  uv run --locked --group release maturin build --release --locked --zig --out dist/pypi \
    --target "$machine-unknown-linux-musl" --compatibility musllinux_1_2
  uv run --locked --group release maturin build --release --locked --zig --out dist/pypi \
    --target "$machine-unknown-linux-gnu" --compatibility manylinux_2_17
done
uv run --locked --group release maturin sdist --out dist/pypi
uv run --locked --group release twine check --strict dist/pypi/*
cargo publish --locked --dry-run

npm run --prefix home-assistant/card build
mkdir dist/component
git archive HEAD:custom_components/ebo_rs | tar -x -C dist/component
cp custom_components/ebo_rs/ebo-rs-card.js dist/component
version=$(jq -r .version dist/component/manifest.json)
jq --arg program "ebo-rs==$version" '.requirements = [$program]' \
  custom_components/ebo_rs/manifest.json >dist/component/manifest.json
(cd dist/component && zip -qr ../ebo_rs.zip .)
