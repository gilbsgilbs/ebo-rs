# Releasing

With [cargo-release](https://github.com/crate-ci/cargo-release):

```bash
cargo release 0.2.0             # shows what it would do
cargo release 0.2.0 --execute
```

This sets the version, commits, tags and pushes. The [release workflow](.github/workflows/release.yml)
then publishes the wheels to PyPI and the crate to crates.io, and creates the GitHub
release that HACS installs. A manual run of the workflow builds the packages without
publishing them.
