# Contributing to Lyra

Thanks for your interest in contributing to Lyra!

## Getting Started

1. Install the system libraries listed in [README.md](README.md#for-developers) and
   the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml).
2. Run Lyra with offline mock data — no Apple Music account or FairPlay libraries needed:
   ```bash
   make dev
   ```
3. Read [`crates/README.md`](crates/README.md) to see how the workspace crates fit together.

## Development Workflow

Before opening a pull request, run the full local verification suite:

```bash
# C formatting, rustfmt, clippy (-D warnings), and shell syntax checks
scripts/lint.sh

# Auto-format C and Rust sources if needed
scripts/lint.sh --fix

# Run the full workspace test suite
cargo test --workspace

# Run MPRIS2 D-Bus integration tests
dbus-run-session -- cargo test -p lyra-mpris -- --include-ignored
```

For UI work, debug builds support headless snapshot rendering (`crates/lyra-app/README.md`):

```bash
cargo build -p lyra-app
./target/debug/lyra --snap /tmp/home.png --scene home-playing --size 1440x900 --scale 1 --settle
```

## Important Rules

- **Never commit proprietary files or credentials.** Apple's FairPlay libraries (`rootfs/`),
  account tokens (`MUSIC_TOKEN`, `STOREFRONT_ID`), and device/session files (`adi.pb`,
  `fsi.pdat`, `IC-Info.sids`, `mpl_db/`) are gitignored and must never appear in commits,
  test fixtures, logs, or screenshots.
- **Keep the UI thread non-blocking.** Perform network, disk, and FairPlay calls on
  background tasks and report state back to the UI through `AppHandle::update`.
- **Keep `lyra-stream` safe Rust.** `lyra-stream` enforces `#![forbid(unsafe_code)]`;
  any FFI or `unsafe` code belongs in `lyra-fairplay` with explicit `// SAFETY:` comments.
- **Keep PRs focused.** Small, well-tested pull requests with clear commit messages are
  easiest to review and merge.

## Licensing

By contributing to Lyra, you agree that your contributions will be licensed under the
[MIT License](LICENSE).
