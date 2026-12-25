# Releasing

```bash
scripts/release.sh 0.2.0
```

This sets the version, commits, tags and pushes. The [release workflow](.github/workflows/release.yml)
then publishes the wheels to PyPI and the crate to crates.io, and creates the GitHub
release that HACS installs.

`scripts/package.sh` builds the same packages into `dist/` without publishing them.
