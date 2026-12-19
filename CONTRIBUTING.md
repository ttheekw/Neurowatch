# Contributing to NeuroWatch

Thanks for helping. Bug reports, ideas and pull requests are welcome.

## Before you start

- **Bugs and ideas:** open an [issue](https://github.com/ttheekw/Neurowatch/issues).
  For a larger change, open an issue first so we can agree on the approach.
- **Camera reports:** tested a camera with NeuroWatch? Send a
  [camera report](https://github.com/ttheekw/Neurowatch/issues/new?template=camera-report.yml)
  for the [tested camera list](docs/onvif.md#tested-cameras).
- **Security problems:** do not open a public issue. Report them privately
  through GitHub: **Security → Report a vulnerability**.

## Licence of contributions

NeuroWatch is licensed under the [Apache License 2.0](LICENSE). As section 5
of the License says, a contribution you submit is licensed under the same
terms, unless you clearly state otherwise. You keep the copyright in your work.

## The open-source app and NeuroWatch Cloud

This repository is the whole of NeuroWatch: live view, recording, playback,
export, discovery and headless mode, and the NeuroWatch Cloud client:
`crates/nw-backend/src/cloud` in the backend and `ui/neurowatch/cloud` in the
desktop app (Settings → Cloud, the status bar light, the tray's cloud state,
the `neurowatch cloud` commands and the local assistant server,
`neurowatch mcp`).
`crates/nw-cloud-protocol` holds the types shared with the cloud server
(`crates/nw-api`).

A default build runs up to 16 cameras (`FREE_CAMERA_LIMIT` in
`crates/nw-backend/src/edition.rs`), like the free downloads. Building the
backend with the `unlimited` feature (`--features nw-backend/unlimited`;
`--edition unlimited` or `-Edition unlimited` in the packaging scripts) lifts
the limit. This is a build choice, not a licence check.

Keep the app working without the cloud: it must never be required for local
recording, live view or playback.

## Development setup

On Ubuntu or Debian:

```bash
./neurowatch.sh --bootstrap --system --yes   # build tools and libraries (uses sudo)
./neurowatch.sh                              # build the backend and open the app
```

## Checks before a pull request

GitHub runs these on every pull request and every merge to `main` (the CI
workflow); each run's summary page lists the passed, failed and skipped tests.
Run them locally first:

```bash
cargo fmt --all
cargo clippy --workspace --all-features -- -D warnings
cargo test --workspace --all-features
uv run ruff check ui/ && uv run ruff format --check ui/
uv run mypy ui/neurowatch/
QT_QPA_PLATFORM=offscreen uv run pytest
```

## Conventions

- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/):
  `type(scope): summary`, for example `fix(ui): keep the wall size on GNOME`.
- Describe what users will notice in the pull request; release notes are written from it.
- Rust: no `unwrap()`/`expect()` outside tests and startup, no `panic!()` in
  library code, never hold a lock across `.await`.
- Python: type hints on public functions, never block the Qt main thread, and
  `headless.py` and `service/` must not import Qt.
