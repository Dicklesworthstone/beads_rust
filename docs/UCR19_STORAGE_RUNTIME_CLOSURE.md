# Bundled `br` Storage and Runtime Closure Qualification (UCR-19)

This document records the reproducible storage, runtime, and RaptorQ codec closure qualification for `beads_rust` (`br`), supporting FrankenOS §3.6 (`UCR-19` / `GOV.03`) while keeping the standalone host `br` CLI usable independently of image admission.

## Bundled vs. Host Feature Profiles

| Profile | Cargo Flags | Competing Runtimes (`tokio`, etc.) | Single `asupersync` Line | Single RaptorQ Source | Purpose |
|---|---|---|---|---|---|
| `bundled` | `--no-default-features` | None (`0`) | `asupersync 0.6.2` (`features = []`) | `asupersync::raptorq` (built-in) | Image-admissible `br` CLI without host self-updater |
| `bundled-mcp` | `--no-default-features --features mcp` | None (`0`) | `asupersync 0.6.2` (`default`, `native-runtime`, `nightly-outcome-try`, `proc-macros`, `runtime-core`, `tls`, `tls-core`, `tls-ring`, `tls-webpki-roots`) | `asupersync::raptorq` (built-in) | Bundled `br` with optional FastMCP server (`fastmcp-rust 0.14.0`) |
| `host-default` | *(default: `self_update`)* | `tokio 1.54.1` via `self_update -> reqwest -> hyper` | `asupersync 0.6.2` (`features = []`) | `asupersync::raptorq` (built-in) | Standalone host CLI (`br upgrade`); intentionally kept independent of image admission |

## Resolved Package Closure (`x86_64-unknown-linux-gnu`, `Cargo.lock`)

All pinned storage, runtime, and optional MCP packages resolve from `registry+https://github.com/rust-lang/crates.io-index`:

| Package | Version | Checksum (SHA-256) | Unified Features (`bundled`: `--no-default-features`) |
|---|---|---|---|
| `asupersync` | `=0.6.2` | `e5b2e20bf4312b9fedbc06d6c7244e994119b987946f44f82a447e3bc3c9bb03` | `[]` |
| `fsqlite` | `=0.5.1` | `cc1f76a80cf39a38752787343499f6378269abe8314c4c665a641fe0b96bda71` | `fts5`, `icu`, `linux-asupersync-uring`, `misc`, `native`, `rtree` |
| `fsqlite-core` | `=0.5.1` | `999d03e5f0bbfafeabb41607dbf1747d3e7a2763fca493bbf516a866899340ce` | `default`, `diagnostic-pragmas`, `ext-fts5`, `ext-icu`, `ext-json`, `ext-misc`, `ext-rtree`, `extensions`, `linux-asupersync-uring`, `native` |
| `fsqlite-vfs` | `=0.5.1` | `2f9ee4c34255b26a3303a9af587c44497c9a24200f234b7488e9be9101648531` | `default`, `linux-asupersync-uring`, `native` |
| `fsqlite-wal` | `=0.5.1` | `36d8c263a5044b045dad94daa5559bbd9a67a52cd43ea1ace69a0797dddece8d` | `default`, `native` |
| Remaining 16 `fsqlite-*` crates | `=0.5.1` | uniform `crates.io` | `default`, `native` (+ `encryption` on `fsqlite-pager`, `decision-log-json` on `fsqlite-planner`, `ext-*` on `fsqlite-func`) |

- **Storage family uniformity:** All 20 `fsqlite*` crates resolve to `0.5.1` from `crates.io` with zero duplicate identities.
- **Single runtime line:** `asupersync 0.6.2` is shared by `beads_rust`, all 8 `fsqlite*` crates that depend on `asupersync`, and (when `--features mcp` is enabled) all 5 `fastmcp-* 0.14.0` crates.
- **Single RaptorQ codec source:** `fsqlite-wal 0.5.1` imports `asupersync::raptorq` directly (`wal_fec.rs` and `native_commit/durable/codec.rs`). Zero external `raptorq`, `wirehair`, `reed-solomon-*`, or aliased FEC crates exist in `Cargo.lock` or any resolved profile.

## Open Upstream Gaps (Honest Boundaries)

1. **UCR-42 bounded-stack storage pin (`Dicklesworthstone/frankensqlite#547`, open):**
   - The current pinned storage release (`fsqlite 0.5.1`) still depends on `stacker 0.1.25` -> `psm 0.1.32` -> `cc 1.11.2` through both facade and core on non-wasm32 targets:
     - `beads_rust 0.7.6 -> fsqlite 0.5.1 -> stacker 0.1.25 -> psm 0.1.32` (`cc 1.11.2` build dep)
     - `beads_rust 0.7.6 -> fsqlite-core 0.5.1 -> stacker 0.1.25 -> psm 0.1.32` (`cc 1.11.2` build dep)
   - `scripts/qualify_ucr19_closure.py` reports `ucr42_bounded_stack.status = "not_satisfied"` in advisory mode and **fails closed (exit 1)** when `--require-ucr42` is passed.
   - `Cargo.toml` keeps `[profile.dev]` and `[profile.test]` at `opt-level = 1` so unoptimized `fsqlite` schema paths do not overflow Linux's default main-thread stack in the meantime.
2. **GOV.03 canonical `asupersync` + RaptorQ selection (`Dicklesworthstone/asupersync#97`, open):**
   - `beads_rust` currently pins `asupersync =0.6.2` because both `fsqlite 0.5.1` and `fastmcp-rust 0.14.0` require `0.6.2` (whereas `asupersync 0.7.0` is published on crates.io).
   - Once `asupersync#97` publishes the GOV.03 canonical line and downstream storage/MCP crates align on it, pass `--expected-asupersync-version <ver>` to `scripts/qualify_ucr19_closure.py` to enforce exact pin matching.

## Reproducible Verification Commands

All commands keep active trackers and `.beads/` completely untouched:

```bash
# 1. Clean lock vs. two independent transitive mutations (runtime + codec)
PYTHONDONTWRITEBYTECODE=1 python3 scripts/qualify_ucr19_closure.py --profile bundled --verify-mutations

# 2. Full cargo metadata qualification (includes unified feature resolution)
PYTHONDONTWRITEBYTECODE=1 python3 scripts/qualify_ucr19_closure.py \
  --run-cargo-metadata --profile bundled --target x86_64-unknown-linux-gnu

# 3. Strict UCR-42 image-admission gate (currently exits 1 until frankensqlite#547 lands)
PYTHONDONTWRITEBYTECODE=1 python3 scripts/qualify_ucr19_closure.py \
  --run-cargo-metadata --profile bundled --target x86_64-unknown-linux-gnu --require-ucr42

# 4. Offline unit & mutation gate tests + existing fsqlite family gate
PYTHONDONTWRITEBYTECODE=1 python3 tests/test_ucr19_closure_gate.py
PYTHONDONTWRITEBYTECODE=1 python3 tests/test_fsqlite_family_gate.py

# 5. Bundled profile (--no-default-features) disposable tracker E2E + public library round-trip
cargo test --locked --no-default-features --test e2e_ucr19_closure

# 6. Standalone host profile (default features: self_update) E2E verification
cargo test --locked --test e2e_ucr19_closure
```
