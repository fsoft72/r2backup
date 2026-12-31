//! GNU tar child process.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use anyhow::{Context, bail};

/// Messages of an incremental dump that report no problem.
const NOTICES: [&str; 2] = [": Directory is new", ": Directory has been renamed"];
/// Marks a directory that tar recorded as renamed.
const RENAMED: &str = ": Directory has been renamed from ";

/// Number of stderr lines kept for warnings and error messages.
const KEPT_LINES: usize = 100;

/// What to archive.
pub struct CreateSpec<'a> {
    /// Snapshot file of `--listed-incremental`, updated by tar.
    pub snapshot: &'a Path,
    /// Paths relative to `/`, as returned by `relative_paths`.
    pub paths: &'a [String],
    /// Exclude patterns; a leading `/` anchors one at the root.
    pub excludes: &'a [String],
    /// Directory left out of the archive, taken literally.
    pub skip: Option<&'a str>,
    /// Print file names to stderr.
    pub verbose: bool,
}

/// Outcome of a tar run.
#[derive(Debug)]
pub enum TarStatus {
    /// Exit status 0.
    Ok,
    /// Exit status 1: some files changed while being read.
    Warnings(Vec<String>),
    /// Any other status, or killed by a signal.
    Failed(Vec<String>),
}

/// How a tar run ended.
#[derive(Debug)]
pub struct TarExit {
    pub status: TarStatus,
    /// A directory was recorded as renamed since the snapshot.
    pub renamed: bool,
}

/// What was read from the stderr of tar.
#[derive(Debug, Default)]
struct Stderr {
    /// Last messages of tar itself, without names listed by `--verbose`.
    messages: Vec<String>,
    renamed: bool,
}

/// Maps an exit code to a status.
pub fn classify(code: Option<i32>, stderr: Vec<String>) -> TarStatus {
    match code {
        Some(0) => TarStatus::Ok,
        Some(1) => TarStatus::Warnings(stderr),
        _ => TarStatus::Failed(stderr),
    }
}

/// Returns the first line of `tar --version`, failing if it is not GNU tar.
pub fn version() -> anyhow::Result<String> {
    let output = Command::new("tar")
        .arg("--version")
        .env("LC_ALL", "C")
        .output()
        .context("cannot run tar")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text.lines().next().unwrap_or_default();
    if !first.contains("GNU tar") {
        bail!("GNU tar is required, found {first:?}");
    }
    Ok(first.to_string())
}

/// Canonical absolute paths without the leading slash (`.` for `/`).
pub fn relative_paths(paths: &[PathBuf]) -> anyhow::Result<Vec<String>> {
    paths
        .iter()
        .map(|path| {
            let full = path
                .canonicalize()
                .with_context(|| format!("cannot back up {}", path.display()))?;
            let text = full
                .to_str()
                .with_context(|| format!("path is not UTF-8: {}", full.display()))?;
            let relative = text.trim_start_matches('/');
            Ok(if relative.is_empty() { "." } else { relative }.to_string())
        })
        .collect()
}

/// A running tar; it is killed if dropped before `wait`.
pub struct TarProcess {
    child: Child,
    stderr: Option<JoinHandle<Stderr>>,
}

impl TarProcess {
    /// Archives to stdout.
    pub fn create(spec: &CreateSpec) -> anyhow::Result<Self> {
        let mut command = Command::new("tar");
        command
            .args(["--create", "--file=-"])
            .arg(_option("--listed-incremental=", spec.snapshot))
            .args(["--no-check-device", "--acls", "--xattrs", "--numeric-owner"])
            // Always report renames: a delta holding one is not reliable.
            .arg("--warning=rename-directory");
        // Matching switches apply to what follows them. Never pass `--wildcards`:
        // GNU tar 1.35 then stops recording deletions in incremental dumps.
        for pattern in spec.excludes {
            if pattern.starts_with('/') {
                command.arg("--anchored");
                _exclude_anchored(&mut command, pattern);
                command.arg("--no-anchored");
            } else {
                command.arg(format!("--exclude={pattern}"));
            }
        }
        // Last, so that its switches do not reach the patterns above.
        if let Some(directory) = spec.skip {
            command.args(["--anchored", "--no-wildcards"]);
            _exclude_anchored(&mut command, directory);
        }
        if spec.verbose {
            command.arg("--verbose");
        }
        command.arg("--directory=/").arg("--").args(spec.paths);
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        Self::_spawn(command, spec.verbose)
    }

    /// Extracts the archive read from stdin into `target`.
    pub fn extract(target: &Path, verbose: bool) -> anyhow::Result<Self> {
        let mut command = Command::new("tar");
        command.args([
            "--extract",
            "--file=-",
            "--listed-incremental=/dev/null",
            "--acls",
            "--xattrs",
            "--xattrs-include=*",
            "--numeric-owner",
            "--same-permissions",
        ]);
        command.arg(_option("--directory=", target));
        if verbose {
            command.arg("--verbose").stdout(Stdio::inherit());
        } else {
            command.stdout(Stdio::null());
        }
        command.stdin(Stdio::piped());
        Self::_spawn(command, verbose)
    }

    /// Lists the archive read from stdin; names come out of stdout.
    pub fn list() -> anyhow::Result<Self> {
        let mut command = Command::new("tar");
        command.args([
            "--list",
            "--verbose",
            "--file=-",
            "--listed-incremental=/dev/null",
        ]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        Self::_spawn(command, false)
    }

    /// Starts tar and the thread draining its stderr.
    fn _spawn(mut command: Command, echo: bool) -> anyhow::Result<Self> {
        let mut child = command
            .env("LC_ALL", "C")
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot run tar")?;
        let pipe = child.stderr.take().context("tar has no stderr")?;
        let stderr = Some(thread::spawn(move || _drain(pipe, echo)));
        Ok(Self { child, stderr })
    }

    /// Takes the output pipe.
    pub fn stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Takes the input pipe.
    pub fn stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Waits for tar to end. Take and drop the pipes first.
    pub fn wait(mut self) -> anyhow::Result<TarExit> {
        let status = self.child.wait().context("cannot wait for tar")?;
        let seen = match self.stderr.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => Stderr::default(),
        };
        Ok(TarExit {
            status: classify(status.code(), seen.messages),
            renamed: seen.renamed,
        })
    }

    /// Stops tar.
    pub fn kill(self) {
        drop(self);
    }
}

impl Drop for TarProcess {
    /// Kills and reaps a tar that was not waited for.
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            // Errors mean the process is already gone.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Builds `--name=<path>` without requiring the path to be UTF-8.
fn _option(prefix: &str, path: &Path) -> std::ffi::OsString {
    let mut arg = std::ffi::OsString::from(prefix);
    arg.push(path);
    arg
}

/// Excludes a path from the root; member names start with `./` when `/` is archived.
fn _exclude_anchored(command: &mut Command, path: &str) {
    let relative = path.trim_start_matches('/');
    command.arg(format!("--exclude={relative}"));
    command.arg(format!("--exclude=./{relative}"));
}

/// Reads stderr to the end, keeping the last messages of tar.
fn _drain(pipe: impl Read, echo: bool) -> Stderr {
    let mut kept = VecDeque::new();
    let mut renamed = false;
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    while matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
        let text = String::from_utf8_lossy(&line).trim_end().to_string();
        line.clear();
        if echo {
            eprintln!("{text}");
        }
        // Other lines are file names printed by `--verbose`.
        if !text.starts_with("tar:") {
            continue;
        }
        renamed |= text.contains(RENAMED);
        if NOTICES.iter().any(|notice| text.contains(notice)) {
            continue;
        }
        if kept.len() == KEPT_LINES {
            kept.pop_front();
        }
        kept.push_back(text);
    }
    Stderr {
        messages: kept.into(),
        renamed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn classify_codes() {
        assert!(matches!(classify(Some(0), vec![]), TarStatus::Ok));
        assert!(matches!(classify(Some(1), vec![]), TarStatus::Warnings(_)));
        assert!(matches!(classify(Some(2), vec![]), TarStatus::Failed(_)));
        assert!(matches!(classify(None, vec![]), TarStatus::Failed(_)));
    }

    #[test]
    fn relative_paths_strip_root() {
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().canonicalize().unwrap();
        let got = relative_paths(&[dir.path().to_path_buf(), "/".into()]).unwrap();
        assert_eq!(
            got,
            vec![full.to_str().unwrap()[1..].to_string(), ".".into()]
        );
        let err = relative_paths(&["/no/such/path".into()]).unwrap_err();
        assert!(format!("{err:#}").contains("/no/such/path"));
    }

    #[test]
    fn drain_keeps_tar_messages_among_file_names() {
        let mut text =
            String::from("tar: a: Directory is new\ntar: b: file changed as we read it\n");
        for n in 0..400 {
            text.push_str(&format!("dir/file{n}\n"));
        }
        let seen = _drain(text.as_bytes(), false);
        assert_eq!(seen.messages, vec!["tar: b: file changed as we read it"]);
        assert!(!seen.renamed);
        let seen = _drain(&b"tar: c: Directory has been renamed from 'd'\n"[..], false);
        assert!(seen.renamed);
    }

    #[test]
    fn version_is_gnu() {
        assert!(version().unwrap().contains("GNU tar"));
    }

    #[test]
    fn create_then_extract() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a b"), "hello").unwrap();
        let paths = relative_paths(&[src.path().to_path_buf()]).unwrap();
        let mut create = TarProcess::create(&CreateSpec {
            snapshot: &state.path().join("s.snar"),
            paths: &paths,
            excludes: &[],
            skip: None,
            verbose: false,
        })
        .unwrap();
        let mut extract = TarProcess::extract(out.path(), false).unwrap();
        let mut from = create.stdout().unwrap();
        let mut to = extract.stdin().unwrap();
        let mut archive = Vec::new();
        from.read_to_end(&mut archive).unwrap();
        // tar may close the pipe before the end padding: with a long one it does.
        archive.resize(archive.len() + (1 << 20), 0);
        if let Err(e) = to.write_all(&archive) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
        }
        drop(to);
        assert!(matches!(create.wait().unwrap().status, TarStatus::Ok));
        assert!(matches!(extract.wait().unwrap().status, TarStatus::Ok));
        let restored = out.path().join(&paths[0]).join("a b");
        assert_eq!(fs::read_to_string(restored).unwrap(), "hello");
    }
}
