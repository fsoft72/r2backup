# r2backup - design

Date: 2026-12-12
Status: draft, waiting for approval

## Intent

A command line tool that backs up directories of a Linux server to
Cloudflare R2, run unattended every night by cron. The archive is streamed
to R2 in parts while it is being built (the whole archive never exists on
the local disk), is encrypted, and has a manifest stored outside the
archive. The same tool lists all backups in the bucket and restores any of
them.

## Goals

- Command syntax close to `tar cvj ...`.
- Full backups and delta backups. A delta is **differential**: it holds what
  changed since the last full backup, not since the previous delta.
  Restore = one full + at most one delta.
- Memory and local disk use bounded with respect to data size. GNU tar's
  memory and snapshot file still grow with the number of files.
- Unattended: no password prompt, meaningful exit codes, quiet on success.
- The server can create backups but cannot decrypt them.

## Non-goals (v1)

- Deduplication, incremental chains (delta of a delta).
- Resuming an interrupted upload (the next run starts over).
- Windows and macOS.
- Built-in scheduler, daemon, email or chat notifications, GUI.
- Consistent snapshots of live databases or changing files. Dump them before
  the backup runs.

## Anti-goals

- A run that reports success but cannot be restored.
- A half-written backup that shows up in the list.
- Needing the private key on the backed up server.

## Constraints

- Linux, GNU tar (developed against 1.35).
- R2 S3 API multipart upload: at most 10,000 parts, all the same size except
  the last one.
- Project rules: English identifiers and comments, JSDoc-style doc comments
  on public items, `CHANGES.md` kept up to date, no long dash character.

## Approaches

1. **Rust program driving GNU tar (chosen).** tar handles permissions,
   links, renames and deletions; the program does the rest. Needs GNU tar on
   the server.
2. All in Rust, with its own file scanner and index. No dependency, much
   more code, and filesystem corner cases surface only at restore time.
3. Bash script `tar | zstd | age | rclone`. Small, but listing, manifests,
   pipeline errors and pruning become fragile.

restic was also considered. It covers most of the need with no code, but has
no readable external manifest, no tar-like syntax and only symmetric
encryption (the server can read all backups). The owner chose to write the
tool.

## Design

### Commands

The first argument is a bundle of letters, as in tar: `c` create, `t` list,
`x` extract, `v` verbose, `f` the next argument is the name.

```
r2backup cvf <job> [--delta] [--exclude PATTERN]... <path>...
r2backup tf  [<job>] [--json]           list backups
r2backup tvf <backup-id> -i <key>       list the files inside one backup
r2backup xvf <backup-id> -i <key> -C <dir>
r2backup prune <job> --keep-full N [--dry-run]
r2backup keygen                         new age key pair
```

Compression is always zstd, so there is no `z` or `j` letter.

Typical cron:

```
0 2 * * 0    r2backup cf web /etc /var/www
0 2 * * 1-6  r2backup cf web --delta /etc /var/www
```

### Configuration

`/etc/r2backup/config.toml` (override with `--config`): R2 account id or
endpoint, bucket, age public keys (one or more), state directory (default
`/var/lib/r2backup`), part size (default 64 MiB). R2 credentials come from
environment variables or from the config file; the program refuses a config
file holding secrets if it is readable by group or others.

A job name is unique per server. Several servers sharing a bucket use
different job names; the manifest records the hostname.

### Pipeline

Create: `tar | zstd | age | multipart upload`, all in streaming.

With 64 MiB parts and 4 parallel uploads, upload buffers take around 320 MiB
(tar not included) and the
largest possible backup is 625 GiB. Each part is retried with backoff. On
failure or on SIGINT/SIGTERM the multipart upload is aborted. If the process
is killed harder, R2's lifecycle rule for incomplete multipart uploads
removes the leftovers.

A per-job lock prevents two runs of the same job from overlapping.

### Objects in the bucket

```
<job>/<UTC timestamp>-<full|delta>/archive.tar.zst.age
<job>/<UTC timestamp>-<full|delta>/manifest.json
```

The backup id is `<job>/<UTC timestamp>-<type>`. The manifest is uploaded
**last**: a backup exists only if its manifest exists.

Manifest (plain JSON, no file names): format version, id, job, hostname,
type, parent id (delta only), start and end time, backed up paths, excludes,
archive key, encrypted size, uncompressed size, SHA-256 of the encrypted
object, part size, recipients, r2backup and tar versions, warnings.

### Delta

tar's `--listed-incremental` snapshot file records the state of the tree.

- Full: tar writes a new snapshot file. Only after the manifest is uploaded
  it replaces the job's saved "last full" snapshot (atomic rename).
- Delta: tar works on a temporary **copy** of the last full snapshot, which
  is then discarded. So every delta refers to the full.
- `--no-check-device`, so that changed device numbers (LVM, NFS) do not turn
  a delta into a full copy.

A delta falls back to a full backup, with a warning, when: there is no saved
snapshot, the full's manifest is no longer on R2, or paths, excludes or
recipients differ from those of the full (so one key restores the chain).

### tar exit status

- 0: success.
- 1 (files changed while being read): backup is kept, warnings recorded in
  the manifest, r2backup exits 1.
- 2 (for example an unreadable file): upload aborted, no backup, r2backup
  exits 2. A silently partial backup is worse than a failed one.

r2backup exit codes: 0 ok, 1 ok with warnings, 2 failed. Errors and warnings
go to stderr, so cron mails them.

### Restore

- Needs a config with bucket credentials and the private key (`-i`). Works on
  a different machine.
- Before writing anything: both manifests present (for a delta) and the key
  is one of the recipients.
- Target directory must be empty or missing. tar deletes files while applying
  a delta, so restoring over live data is refused.
- Restoring a delta applies the full first, then the delta, with
  `--listed-incremental=/dev/null`.
- Permissions, numeric owners, ACLs and extended attributes are preserved.
- The SHA-256 of the downloaded object is checked against the manifest; a
  mismatch is a failure.
- Archives are standard, so they can be restored without r2backup: download,
  `age -d`, `zstd -d`, GNU tar. The README documents this.

### Prune

Keeps the newest N full backups of a job and removes older fulls together
with their deltas. N must be at least 1. It deletes the manifest first, then
the archive. Archives without a manifest and older than 7 days are removed
too. Prune is never automatic: add it to cron if wanted.

## Known limits

- The manifest is not signed and age public key encryption does not prove who
  wrote an archive. Someone with write access to the bucket can replace a
  backup.
- A compromised server cannot read old backups but can delete them with its
  R2 token. R2 bucket locks can reduce this; setting them up is outside this
  tool.
- Losing the private key means losing every backup.

## Testing

Test driven. Storage sits behind an interface with an in-memory
implementation, so tests run with real tar and no network: full, delta with
added, changed, renamed and deleted files, restore and compare, failures
leaving no manifest, prune selection. A test against a real R2 bucket runs
only when credentials are provided in the environment.

## Left to the builder

Rust crates, module layout, argument parsing approach, log format, table
layout of the list output.
