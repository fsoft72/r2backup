# r2backup

Encrypted full and differential backups of a Linux server, streamed to
Cloudflare R2. The archive is never written whole to the local disk.

- GNU tar archives, zstd compresses, [age](https://age-encryption.org) encrypts.
- A **delta** holds what changed since the last **full** backup, so a restore
  needs one full and at most one delta.
- The server only needs the public key: it cannot decrypt its own backups.

## Install

Requirements on the server: Linux and GNU tar.

Each [release](https://github.com/fsoft72/r2backup/releases) has a statically
linked binary for x86_64 and one for arm64 (`aarch64`), with their checksums.
Download the binary for your server and `SHA256SUMS`, then:

```sh
sha256sum -c --ignore-missing SHA256SUMS
sudo install -m 755 r2backup-*-"$(uname -m)"-unknown-linux-musl /usr/local/bin/r2backup
```

To build from source instead, with Rust 1.94.1 or newer:

```sh
cargo build --release
sudo install -m 755 target/release/r2backup /usr/local/bin/
```

A binary built this way depends on the C library of the build machine: build on
the same distribution as the server, or on an older one.

## Set up

1. In the Cloudflare dashboard create an R2 bucket and an API token with
   *Object Read & Write* permission limited to that bucket.
2. On a machine that is **not** the server, create a key pair:

   ```sh
   r2backup keygen > r2backup.key
   ```

   Keep `r2backup.key` safe, with a second copy. **If it is lost, every backup
   is lost.** The `public key:` line goes in the server configuration.
3. On the server, create the configuration from
   [`config.example.toml`](config.example.toml):

   ```sh
   sudo install -d -m 700 /etc/r2backup
   sudo install -m 600 config.example.toml /etc/r2backup/config.toml
   sudo nano /etc/r2backup/config.toml
   ```

## Use

The first argument works like in `tar`: `c` create, `t` list, `x` extract,
`v` verbose, `f` a name follows. Compression is always zstd, so there is no `z`
or `j`.

```sh
r2backup cvf web /etc /var/www                  # full backup of job "web"
r2backup cf web --delta /etc /var/www           # changes since that full
r2backup tf                                     # all backups
r2backup tf web --json                          # one job, as JSON
r2backup tvf <backup-id> -i r2backup.key        # files inside one backup
r2backup xvf <backup-id> -i r2backup.key -C /tmp/restore
r2backup prune web --keep-full 4 --dry-run      # what would be removed
r2backup prune web --keep-full 4
```

`--config PATH` selects another configuration file.

- A job name identifies one set of backups. Servers sharing a bucket must use
  different job names.
- `--exclude PATTERN` is a tar exclude pattern, repeatable. With a leading `/`
  it matches from the root only (`/var/www/cache`); without, it matches at any
  depth (`*.log`).
- Symbolic links given as a path to back up are resolved; links inside the tree
  are stored as links.
- A delta becomes a full backup, with a warning, when there is no previous full
  on this machine, it is no longer in the bucket, or the paths, excludes or
  recipients changed, or a directory was renamed (GNU tar cannot always
  restore renames from a delta).

## Cron

```cron
0 2 * * 0    /usr/local/bin/r2backup cf web /etc /var/www
0 2 * * 1-6  /usr/local/bin/r2backup cf web --delta /etc /var/www
30 3 * * 0   /usr/local/bin/r2backup prune web --keep-full 4
```

A successful run prints nothing. Warnings and errors go to stderr.

| Exit status | Meaning |
|-------------|---------|
| 0 | ok |
| 1 | done, with warnings (for example a file changed while being read) |
| 2 | failed: no backup was stored |

An unreadable file makes the whole backup fail. Dump live databases to a file
before the backup runs.

## Restore

On any machine with a configuration holding the bucket credentials and with the
secret key:

```sh
r2backup tf
r2backup xvf web/20261212T020000Z-delta -i r2backup.key -C /tmp/restore
```

The target must be empty or missing, because applying a delta deletes files.
Restoring a delta applies its full first. Paths are recreated below the target
(`/tmp/restore/etc/...`). Run as root to restore file owners.

### Without r2backup

The archives are standard files. Download `<backup-id>/archive.tar.zst.age`
with any S3 client, then, for the full and then for the delta:

```sh
age -d -i r2backup.key archive.tar.zst.age | zstd -d \
    | tar -x --listed-incremental=/dev/null -C /tmp/restore
```

The `parent_id` field of the delta's `manifest.json` names its full.

## Known limits

- Manifests are not signed, and public key encryption does not prove who wrote
  an archive: whoever can write to the bucket can replace a backup.
- A compromised server cannot read old backups, but its token can delete or
  overwrite them. R2 bucket locks reduce this risk.
- Keys are classic age X25519 keys, which are not resistant to a future quantum
  computer. Recent `age` releases print a warning about it.
- One backup can be at most 10000 parts: 625 GiB with the default 64 MiB parts.
- tar memory use and the snapshot file grow with the number of files.
- An interrupted upload is not resumed: the next run starts over.

## Release

```sh
./scripts/release.sh 1.2.3
```

The version must be greater than the one in `Cargo.toml`. The script runs the
tests on a clean `master`, updates the version, commits, tags and pushes. The
tag starts the workflow that tests and builds the MUSL binaries for x86_64 and
arm64, then publishes the release with `SHA256SUMS`. Running the workflow by
hand tests and builds without publishing.

## Development

```sh
cargo test
```

Tests use real GNU tar and an in memory storage. To test the R2 adapter against
a bucket, set `R2BACKUP_TEST_CONFIG` to a configuration file; the test writes
and deletes objects under `r2backup-test/`.
