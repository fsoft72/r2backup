# Changes

## 2026-12-12

- Added design document for r2backup (`docs/superpowers/specs/2026-12-12-r2backup-design.md`).
- Added implementation plan (`docs/superpowers/plans/2026-12-12-r2backup.md`).
- Added project scaffold and tar-like command line parsing.
- Added configuration loading and age key handling.
- Added manifest format and storage interface with an in memory implementation.
- Added fixed size part writer.
- Added GNU tar wrapper.
- Added job lock and last full backup state.
- Added full and differential backup.
- Added restore and archive content listing.
- Added backup listing and pruning; manifests must match their location.
- Added R2 storage adapter.
- Wired all commands, added README and example configuration.
- Fixed: renamed directories force a full backup, root excludes are anchored, changed file warnings are never lost, signals act while tar is silent.
- Added GitHub release workflow (static MUSL binary with SHA256SUMS) and `scripts/release.sh`.

## 2026-12-14

- Release workflow also tests and builds a static arm64 (`aarch64-unknown-linux-musl`) binary on a native runner; it can be run by hand without publishing.

## 2026-12-31

- Fixed: a delta that finds a renamed directory becomes a full backup even when R2 refuses to abort the upload, as it does with a bucket lock; the refusal is now a warning.
- Fixed the `create_then_extract` test, which failed at times when tar closed its input before the end padding.
