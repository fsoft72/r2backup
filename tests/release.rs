//! scripts/release.sh, run on a throwaway crate with a local remote.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A tiny repository with its bare remote.
struct Repo {
    _root: tempfile::TempDir,
    work: PathBuf,
    remote: PathBuf,
}

/// Runs a command with a fixed git identity.
fn run(dir: &Path, program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap()
}

/// Runs git and returns its trimmed output, failing on error.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = run(dir, "git", args);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

impl Repo {
    /// Creates a crate at version 0.2.0, committed and pushed.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let (work, remote) = (root.path().join("work"), root.path().join("remote.git"));
        fs::create_dir_all(work.join("src")).unwrap();
        fs::create_dir_all(work.join("scripts")).unwrap();
        fs::write(
            work.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(work.join("src/lib.rs"), "//! Demo.\n").unwrap();
        fs::write(work.join(".gitignore"), "/target\n").unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/release.sh");
        fs::copy(script, work.join("scripts/release.sh")).unwrap();
        assert!(
            run(&work, "cargo", &["generate-lockfile", "--offline"])
                .status
                .success()
        );
        git(
            root.path(),
            &["init", "-q", "--bare", "-b", "master", "remote.git"],
        );
        git(&work, &["init", "-q", "-b", "master"]);
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "start"]);
        git(
            &work,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&work, &["push", "-qu", "origin", "master"]);
        Self {
            _root: root,
            work,
            remote,
        }
    }

    /// Runs the release script.
    fn release(&self, args: &[&str]) -> Output {
        let mut all = vec!["scripts/release.sh"];
        all.extend(args);
        run(&self.work, "bash", &all)
    }

    /// Asserts that a release was refused and nothing changed.
    fn assert_refused(&self, args: &[&str]) {
        let head = git(&self.work, &["rev-parse", "HEAD"]);
        let out = self.release(args);
        assert!(!out.status.success(), "{args:?} was accepted");
        assert_eq!(git(&self.work, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&self.remote, &["rev-parse", "master"]), head);
    }
}

#[test]
fn releases_a_greater_version() {
    let repo = Repo::new();
    let out = repo.release(&["0.10.0"]);
    assert!(out.status.success(), "{out:?}");
    let manifest = fs::read_to_string(repo.work.join("Cargo.toml")).unwrap();
    assert!(manifest.contains("version = \"0.10.0\""));
    let lock = fs::read_to_string(repo.work.join("Cargo.lock")).unwrap();
    assert!(lock.contains("version = \"0.10.0\""));
    let head = git(&repo.work, &["rev-parse", "HEAD"]);
    assert_eq!(git(&repo.remote, &["rev-parse", "master"]), head);
    assert_eq!(git(&repo.remote, &["rev-parse", "0.10.0^{commit}"]), head);
    assert_eq!(git(&repo.work, &["status", "--porcelain"]), "");
}

#[test]
fn refuses_bad_versions() {
    let repo = Repo::new();
    for args in [
        &[][..],
        &["0.2.0"],
        &["0.1.9"],
        &["v0.3.0"],
        &["0.3"],
        &["0.03.0"],
        &["0.3.0", "extra"],
    ] {
        repo.assert_refused(args);
    }
}

#[test]
fn refuses_a_dirty_tree_and_other_branches() {
    let repo = Repo::new();
    fs::write(repo.work.join("notes"), "x").unwrap();
    repo.assert_refused(&["0.3.0"]);
    fs::remove_file(repo.work.join("notes")).unwrap();
    git(&repo.work, &["checkout", "-qb", "feature"]);
    repo.assert_refused(&["0.3.0"]);
}

#[test]
fn failing_tests_leave_the_version_untouched() {
    let repo = Repo::new();
    fs::write(
        repo.work.join("src/lib.rs"),
        "//! Demo.\n#[test]\nfn broken() {\n    panic!();\n}\n",
    )
    .unwrap();
    git(&repo.work, &["commit", "-qam", "broken"]);
    git(&repo.work, &["push", "-q"]);
    repo.assert_refused(&["0.3.0"]);
    assert_eq!(git(&repo.work, &["status", "--porcelain"]), "");
    assert_eq!(git(&repo.work, &["tag"]), "");
}
