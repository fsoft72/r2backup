//! Tar-like command line parsing.

use std::path::PathBuf;

use anyhow::{Context, bail};

/// Configuration file used when `--config` is not given.
pub const DEFAULT_CONFIG: &str = "/etc/r2backup/config.toml";

/// Usage text printed by `help` and after a command line error.
pub const USAGE: &str = "\
usage:
  r2backup cvf <job> [--delta] [--exclude PATTERN]... <path>...
  r2backup tf  [<job>] [--json]
  r2backup tvf <backup-id> -i <key>
  r2backup xvf <backup-id> -i <key> -C <dir>
  r2backup prune <job> --keep-full N [--dry-run]
  r2backup keygen
options:
  --config PATH   configuration file (default /etc/r2backup/config.toml)
";

/// A parsed command line.
#[derive(Debug)]
pub struct Invocation {
    /// Configuration file to load.
    pub config: PathBuf,
    /// What to do.
    pub command: Command,
}

/// The requested operation.
#[derive(Debug)]
pub enum Command {
    /// `c`: create a full or delta backup.
    Backup {
        job: String,
        paths: Vec<PathBuf>,
        excludes: Vec<String>,
        delta: bool,
        verbose: bool,
    },
    /// `t`: list the backups in the bucket.
    List { job: Option<String>, json: bool },
    /// `tv`: list the files inside one backup.
    ListFiles { id: String, identity: PathBuf },
    /// `x`: restore a backup.
    Restore {
        id: String,
        identity: PathBuf,
        target: PathBuf,
        verbose: bool,
    },
    /// Remove old backups.
    Prune {
        job: String,
        keep_full: usize,
        dry_run: bool,
    },
    /// Generate a key pair.
    Keygen,
    /// Print usage.
    Help,
}

/// Options and positional arguments following the command word.
#[derive(Default)]
struct Args {
    config: Option<PathBuf>,
    identity: Option<PathBuf>,
    target: Option<PathBuf>,
    excludes: Vec<String>,
    keep_full: Option<String>,
    delta: bool,
    json: bool,
    dry_run: bool,
    positional: Vec<String>,
}

impl Args {
    /// Splits the arguments into options and positionals.
    fn _read(args: &[String]) -> anyhow::Result<Self> {
        let mut out = Self::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let mut value = || {
                iter.next()
                    .cloned()
                    .with_context(|| format!("{arg} needs a value"))
            };
            match arg.as_str() {
                "--" => {
                    out.positional.extend(iter.cloned());
                    break;
                }
                "--config" => out.config = Some(value()?.into()),
                "--exclude" => out.excludes.push(value()?),
                "--keep-full" => out.keep_full = Some(value()?),
                "-i" => out.identity = Some(value()?.into()),
                "-C" => out.target = Some(value()?.into()),
                "--delta" => out.delta = true,
                "--json" => out.json = true,
                "--dry-run" => out.dry_run = true,
                other if other.len() > 1 && other.starts_with('-') => {
                    bail!("unknown option {other}")
                }
                _ => out.positional.push(arg.clone()),
            }
        }
        Ok(out)
    }

    /// Fails when an option was given that the command does not use.
    fn _allow(&self, allowed: &[&str]) -> anyhow::Result<()> {
        let given = [
            ("-i", self.identity.is_some()),
            ("-C", self.target.is_some()),
            ("--exclude", !self.excludes.is_empty()),
            ("--keep-full", self.keep_full.is_some()),
            ("--delta", self.delta),
            ("--json", self.json),
            ("--dry-run", self.dry_run),
        ];
        match given
            .iter()
            .find(|(name, set)| *set && !allowed.contains(name))
        {
            Some((name, _)) => bail!("{name} is not valid for this command"),
            None => Ok(()),
        }
    }

    /// Returns the only positional argument.
    fn _single(&self, what: &str) -> anyhow::Result<String> {
        match self.positional.as_slice() {
            [one] => Ok(one.clone()),
            _ => bail!("expected exactly one {what}"),
        }
    }
}

/// Checks that a job name is safe to use in object keys and file names.
pub fn validate_job(job: &str) -> anyhow::Result<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if job.is_empty() || job.starts_with(['.', '-']) || !job.chars().all(allowed) {
        bail!(
            "invalid job name {job:?}: use letters, digits, '.', '_', '-' (not first '.' or '-')"
        );
    }
    Ok(())
}

/// Parses the arguments that follow the program name.
pub fn parse(args: &[String]) -> anyhow::Result<Invocation> {
    // The command word is the first argument that is not `--config PATH`.
    let mut rest = args.to_vec();
    let mut config = None;
    if rest.first().is_some_and(|a| a == "--config") {
        if rest.len() < 2 {
            bail!("--config needs a value");
        }
        config = Some(PathBuf::from(&rest[1]));
        rest.drain(..2);
    }
    let Some(word) = rest.first().cloned() else {
        bail!("missing command");
    };
    let mut opts = Args::_read(&rest[1..])?;
    let config = opts
        .config
        .take()
        .or(config)
        .unwrap_or_else(|| DEFAULT_CONFIG.into());
    let command = match word.as_str() {
        "help" | "--help" | "-h" => Command::Help,
        "keygen" => {
            opts._allow(&[])?;
            Command::Keygen
        }
        "prune" => _parse_prune(&opts)?,
        _ => _parse_bundle(&word, opts)?,
    };
    Ok(Invocation { config, command })
}

/// Parses `prune <job> --keep-full N`.
fn _parse_prune(opts: &Args) -> anyhow::Result<Command> {
    opts._allow(&["--keep-full", "--dry-run"])?;
    let job = opts._single("job")?;
    validate_job(&job)?;
    let keep_full: usize = opts
        .keep_full
        .as_deref()
        .context("prune needs --keep-full N")?
        .parse()
        .context("--keep-full needs a number")?;
    if keep_full == 0 {
        bail!("--keep-full must be at least 1");
    }
    Ok(Command::Prune {
        job,
        keep_full,
        dry_run: opts.dry_run,
    })
}

/// Parses a tar-like letter bundle such as `cvf` and its arguments.
fn _parse_bundle(word: &str, mut opts: Args) -> anyhow::Result<Command> {
    let letters = word.strip_prefix('-').unwrap_or(word);
    let (mut modes, mut verbose, mut file) = (Vec::new(), false, false);
    for letter in letters.chars() {
        match letter {
            'c' | 't' | 'x' => modes.push(letter),
            'v' => verbose = true,
            'f' => file = true,
            'z' | 'j' => bail!("compression is always zstd, remove '{letter}'"),
            _ => bail!("unknown command {word:?}"),
        }
    }
    let [mode] = modes[..] else {
        bail!("use exactly one of 'c', 't', 'x'");
    };
    if mode != 't' && !file {
        bail!("'{mode}' needs 'f' followed by a name");
    }
    match mode {
        'c' => {
            opts._allow(&["--delta", "--exclude"])?;
            if opts.positional.len() < 2 {
                bail!("expected a job name and at least one path");
            }
            let job = opts.positional.remove(0);
            validate_job(&job)?;
            Ok(Command::Backup {
                job,
                paths: opts.positional.iter().map(PathBuf::from).collect(),
                excludes: opts.excludes,
                delta: opts.delta,
                verbose,
            })
        }
        't' if verbose => {
            opts._allow(&["-i"])?;
            Ok(Command::ListFiles {
                id: opts._single("backup id")?,
                identity: opts
                    .identity
                    .clone()
                    .context("listing files needs -i <key>")?,
            })
        }
        't' => {
            opts._allow(&["--json"])?;
            if opts.positional.len() > 1 {
                bail!("expected at most one job name");
            }
            let job = opts.positional.pop();
            job.as_deref().map(validate_job).transpose()?;
            Ok(Command::List {
                job,
                json: opts.json,
            })
        }
        _ => {
            opts._allow(&["-i", "-C"])?;
            Ok(Command::Restore {
                id: opts._single("backup id")?,
                identity: opts.identity.clone().context("restore needs -i <key>")?,
                target: opts.target.clone().context("restore needs -C <dir>")?,
                verbose,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a whitespace separated command line.
    fn p(s: &str) -> anyhow::Result<Invocation> {
        parse(&s.split_whitespace().map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn parses_full_and_delta_backup() {
        assert!(matches!(p("cvf web /etc /var/www").unwrap().command,
            Command::Backup { delta: false, verbose: true, ref paths, .. } if paths.len() == 2));
        assert!(
            matches!(p("cf web --delta --exclude *.log /etc").unwrap().command,
            Command::Backup { delta: true, verbose: false, ref excludes, .. } if excludes == &["*.log"])
        );
    }

    #[test]
    fn parses_list_restore_prune() {
        assert!(matches!(
            p("tf").unwrap().command,
            Command::List {
                job: None,
                json: false
            }
        ));
        assert!(matches!(
            p("tvf web/20261212T020000Z-full -i k.txt").unwrap().command,
            Command::ListFiles { .. }
        ));
        assert!(matches!(
            p("xvf web/20261212T020000Z-full -i k.txt -C /tmp/r")
                .unwrap()
                .command,
            Command::Restore { .. }
        ));
        assert!(matches!(
            p("prune web --keep-full 4 --dry-run").unwrap().command,
            Command::Prune {
                keep_full: 4,
                dry_run: true,
                ..
            }
        ));
    }

    #[test]
    fn config_path_and_double_dash() {
        let inv = p("cf web --config /tmp/c.toml -- --delta").unwrap();
        assert_eq!(inv.config, std::path::PathBuf::from("/tmp/c.toml"));
        assert!(matches!(inv.command,
            Command::Backup { delta: false, ref paths, .. } if paths == &[std::path::PathBuf::from("--delta")]));
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            "cvjf web /etc",
            "czf web /etc",
            "cf web",
            "cf ../x /etc",
            "cf a/b /etc",
            "cf .. /etc",
            "tf a/b",
            "xf id -i k.txt",
            "prune web --keep-full 0",
            "prune ../x --keep-full 1",
            "ctf web",
            "cv web /etc",
            "tf web --delta",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }
}
