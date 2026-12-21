# Contributing

## Commit Convention

This repository uses [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):

```text
<type>[optional scope]: <description>
```

Common types: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
Use `!` after the type/scope (or a `BREAKING CHANGE:` footer) for breaking changes.

## Local Checks

Before opening a pull request, run:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Releases

Releases are automated via `.github/workflows/release.yml` on version tags:

1. Update the version in `Cargo.toml` and move items under `[Unreleased]` to a dated version heading in `CHANGELOG.md`.
2. Commit with `chore(release): prepare vX.Y.Z`.
3. Tag and push: `git tag -a vX.Y.Z -m "vX.Y.Z" && git push origin main vX.Y.Z`.
