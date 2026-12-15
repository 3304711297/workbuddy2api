# Bundled Sidecar Binaries

`workbuddy2api-core-<target-triple>[.exe]` is built from `crates/wb2a-sidecar` and
staged here by `scripts/build-sidecar.mjs` before Tauri checks, tests, or NSIS
bundling run (`externalBin` in `src-tauri/tauri.conf.json`).

Run locally:

```bash
node scripts/build-sidecar.mjs --release
```
