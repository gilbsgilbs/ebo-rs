# Releasing

With [cargo-release](https://github.com/crate-ci/cargo-release):

```bash
cargo release 0.2.0             # shows what it would do
cargo release 0.2.0 --execute
```

This sets the version, commits, tags and pushes. The [release workflow](.github/workflows/release.yml)
then creates the GitHub release, with a changelog made from the commit messages, the component that
Home Assistant installs and the `ebo` program for x86-64 and ARM64. A manual run of the workflow
only builds these files.
