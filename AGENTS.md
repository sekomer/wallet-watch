# Development rules

- Every behavioral change or bug fix must include automated regression tests that would fail without the change. Extend existing tests where appropriate; keep test fixtures deterministic, and never send real Telegram/Bark notifications or use live credentials in tests.
- Put unit tests in the relevant Rust module or integration tests in `tests/`. For alerting changes, explicitly test both detection and suppression, retry/deduplication and restarts when relevant. Do not change or remove an assertion merely to make CI green.
- Run `cargo fmt --all --check`, `cargo clippy --all-targets --locked -- -D warnings`, and `cargo test --locked` before opening a PR. The PR must pass all CI jobs before merging; do not bypass a failing required check. If local execution is unavailable, wait for CI rather than claiming tests passed.
- Use a feature branch and PR. Production deployment must never be used as a test environment.
- Pure documentation changes need no behavioral test; explain that explicitly in the PR.
