//! GNU tar child process.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use anyhow::{Context, bail};

/// Number of stderr lines kept for warnings and error messages.
const KEPT_LINES: usize = 100;

/// What to archive.
pub struct CreateSpec<'a> {
    /// Snapshot file of `--listed-incremental`, updated by tar.
    pub snapshot: &'a Path,
    /// Paths relative to `/`, as returned by `relative_paths`.
    pub paths: &'a [String],
    /// Exclude patterns; a leading `/` is ignored.
    pub excludes: &'a [String],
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
    stderr: Option<JoinHandle<Vec<String>>>,
}

impl TarProcess {
    /// Archives to stdout.
    pub fn create(spec: &CreateSpec) -> anyhow::Result<Self> {
        let mut command = Command::new("tar");
        command
            .args(["--create", "--file=-"])
            .arg(_option("--listed-incremental=", spec.snapshot))
            .args(["--no-check-device", "--acls", "--xattrs", "--numeric-owner"]);
        for pattern in spec.excludes {
            command.arg(format!("--exclude={}", pattern.trim_start_matches('/')));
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
    pub fn wait(mut self) -> anyhow::Result<TarStatus> {
        let status = self.child.wait().context("cannot wait for tar")?;
        let lines = match self.stderr.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => Vec::new(),
        };
        Ok(classify(status.code(), lines))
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

/// Reads stderr to the end, keeping the last lines.
fn _drain(pipe: ChildStderr, echo: bool) -> Vec<String> {
    let mut kept = VecDeque::new();
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    while matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
        let text = String::from_utf8_lossy(&line).trim_end().to_string();
        line.clear();
        if echo {
            eprintln!("{text}");
        }
        if kept.len() == KEPT_LINES {
            kept.pop_front();
        }
        kept.push_back(text);
    }
    kept.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
            verbose: false,
        })
        .unwrap();
        let mut extract = TarProcess::extract(out.path(), false).unwrap();
        let mut from = create.stdout().unwrap();
        let mut to = extract.stdin().unwrap();
        std::io::copy(&mut from, &mut to).unwrap();
        drop(to);
        assert!(matches!(create.wait().unwrap(), TarStatus::Ok));
        assert!(matches!(extract.wait().unwrap(), TarStatus::Ok));
        let restored = out.path().join(&paths[0]).join("a b");
        assert_eq!(fs::read_to_string(restored).unwrap(), "hello");
    }
}
