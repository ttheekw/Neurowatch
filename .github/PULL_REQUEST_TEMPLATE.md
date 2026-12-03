## Summary
<!-- 1-3 bullet points -->

## Type of Change
- [ ] feat — new feature
- [ ] fix — bug fix
- [ ] chore — dependency/tooling update
- [ ] docs — documentation only
- [ ] refactor — no behaviour change
- [ ] perf — performance improvement

## How to Test
<!-- Step-by-step instructions -->

## Pre-Merge Checklist
- [ ] My contribution is licensed under the project's Apache License 2.0
- [ ] `cargo fmt --all` passes
- [ ] `cargo clippy --all-features -- -D warnings` passes
- [ ] `cargo test --all-features` passes
- [ ] `ruff check` and `ruff format --check` pass
- [ ] No `unwrap()`/`expect()` in non-test Rust code
- [ ] No `time.sleep()` on Qt main thread
