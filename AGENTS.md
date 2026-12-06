# Agent & Contributor Guidelines

Guidelines for humans and coding agents working in `BiteFoundry/xlsx`.

## Local verification (run before committing)

```sh
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
node scripts/sync-version.mjs --check
```

## Architecture

- `src/ops.rs` is the only layer that touches workbooks. CLI (`cli.rs`), TUI (`tui.rs`), stdio MCP
  (`mcp.rs`) and HTTP (`serve.rs`) all call it, and it calls `bitefoundry_xlsx::XlsxWorkbook`.
  Do not read or write OOXML parts directly in this repo; engine changes belong in
  `BiteFoundry/bitefoundry-ooxml`.
- `--root` containment and `--read-only` live in `ops::PathScope` and the MCP / HTTP handlers.
  Every new path argument must go through `PathScope::resolve`.

## Repo hygiene rules

- **Toolchain**: pinned via `rust-toolchain.toml`. Do not bypass `cargo fmt` or add crate-wide `#![allow(...)]`.
- **Shared crates**: check `BiteFoundry/bitefoundry-kit` (`CATALOG.md`) before writing any shared runtime, TUI chrome, mouse, theme, HTTP, or MCP helper; do not copy helpers from other apps.
- **Dependencies**: keep `Cargo.toml` lean; unused crates fail `cargo machete`, and advisories/licenses are checked by `cargo deny` (`deny.toml`).
- **Workflows**: pin all GitHub Actions to full 40-character commit SHAs with version comments and minimal `permissions`. Verified by `.github/workflows/audit.yml`.
- **Versions**: bump `Cargo.toml` only, then run `node scripts/sync-version.mjs` to update `package.json`, `server.json` and the `npm/` platform packages.
- **Naming**: describe the product as an ISO/IEC 29500 (`.xlsx` / `.xlsm`) spreadsheet workspace; do not use third-party product brand names in titles or descriptions.
- **Commits**: use Conventional Commits (`feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `ci:`, `chore:`).
- **Scope**: keep changes focused; avoid bundling unrelated refactors with bug fixes.
