# weread

Independent Rust and Slint e-ink reading client for jailbroken Kindle devices, with a shared desktop/Kindle application core.

## Architecture

- `ui/` and `ui/crate/`: Slint presentation layer (no networking, SQL, or Kindle hardware dependencies).
- `src/domain.rs`, `src/preferences.rs`, `src/reader.rs`, `src/article.rs`: device-independent models, preferences, and layout.
- `src/app/`: application use cases and UI controllers.
- `src/source/`: replaceable WeRead HTTP/authentication adapter (`weread.qq.com` and `res.weread.qq.com` credential boundary).
- `src/store.rs`, `src/cache.rs`: local SQLite persistence (single pre-release schema, no migrations) and file-based cover/thumbnail cache.
- `src/platform/`: isolated Kindle hardware/display/input/lifecycle adapter backed by `third_party/kindle-dev-kit`.

## Build and Verification

Run all builds and checks on `ssh test-env` using `/opt/kindle-toolchain/ubuntu-run <workspace> ...`:

- Invariants: `python3 scripts/check-repo-invariants.py && python3 packaging/tests/repo_invariants_test.py`
- Translations: `python3 scripts/check-translations.py`
- Rust tests: `cargo test --locked --all-targets`
- Kindle ARM build & package: `sh scripts/build-kindle.sh && python3 scripts/package-development.py`
