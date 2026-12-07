# Repository Instructions

## Language

- Use Chinese for user-facing conversation, progress updates, questions, and final responses.
- Write code, comments, and documentation in English.

## Verification

- Do not run local tests, builds, or runtime probes unless explicitly authorized in the current task.
- Run verification on `ssh test-env` via `/opt/kindle-toolchain/ubuntu-run <project-dir> <cmd>` (includes `cargo`, `python3`, `check-translations.py`, and `check-repo-invariants.py`). If `test-env` is unavailable, report verification as blocked rather than falling back locally.
- Ordinary code review, documentation edits, and Git operations are not application verification.

## Domain Judgment

- Pre-release persistence: maintain one current schema and snapshot format without migrations, legacy aliases, or compatibility fields (enforced by `scripts/check-repo-invariants.py` and `src/store.rs` tests).
- Architecture boundaries: keep UI, domain, persistence, source adapters, and Kindle platform separate (enforced by `scripts/check-repo-invariants.py`).
- Kindle testing: assume shared behavior across models unless a concrete difference is known; record the tested model and firmware, and keep physical observations separate from emulator results or community claims.
- Source capabilities: do not infer upstream book-download permissions from cover URLs or invent unverified endpoints.
