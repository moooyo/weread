# Kindle Packaging

Stages the standalone Kindle development bundle under `dist/kindle/` via `sh scripts/build-kindle.sh` and packages it via `python3 scripts/package-development.py`.

## Layout

```text
documents/weread.sh
weread/launch.sh
weread/app/weread
weread/app/weread-frame-guard
weread/app/weread-native-query
weread/app/licenses/
weread/app/THIRD_PARTY_NOTICES.md
weread/app/README.md
weread/app/config/device-profile.example
weread/app/config/device-allowlist.example
weread/app/manifest.draft.json
```

## Notes

- Fonts, icons, pinyin dictionary, and interface strings are embedded in the binary; third-party notices are staged under `weread/app/licenses/`.
- Persistent user state and logs live under `/mnt/us/weread/data/`. Ordinary app updates preserve `data/`.
- `packaging/kindle/document-launcher.sh` embeds the grayscale cover thumbnail in its `# Icon:` header (verified by `scripts/check-repo-invariants.py`).
