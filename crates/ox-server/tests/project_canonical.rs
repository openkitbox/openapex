//! Authoritative persisted `canonical` path across multiple clones sharing one
//! git remote and across linked git worktrees.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use ox_server::db::Db;
use ox_server::project::resolve_project;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ox-project-canonical-{tag}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo_with_origin(dir: &Path, remote: &str) {
    fs::create_dir_all(dir).expect("create repo directory");
    run_git(dir, &["init"]);
    run_git(dir, &["remote", "add", "origin", remote]);
    run_git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
}

#[tokio::test]
async fn persisted_canonical_is_authoritative_across_clones_and_updates_when_deleted() {
    let root = TempDir::new("clones");
    let db = Db::open(&root.path().join("ox.db"))
        .await
        .expect("open test db");

    let remote = "https://example.com/org/repo.git";
    let clone_a = root.path().join("clone-a");
    let clone_b = root.path().join("clone-b");
    init_repo_with_origin(&clone_a, remote);
    init_repo_with_origin(&clone_b, remote);

    let clone_a_canonical = fs::canonicalize(&clone_a).expect("canonicalize clone A");
    let clone_b_canonical = fs::canonicalize(&clone_b).expect("canonicalize clone B");

    // First clone establishes the persisted canonical checkout.
    let resolved_a = resolve_project(&db, &clone_a)
        .await
        .expect("resolve clone A");
    assert_eq!(resolved_a.directory, clone_a_canonical);
    assert_eq!(resolved_a.canonical, clone_a_canonical);
    assert_eq!(resolved_a.vcs.as_deref(), Some("git"));

    // Second clone with the same remote resolves to the same project id,
    // keeps its own checkout as `directory`, and returns the authoritative
    // persisted `canonical` (clone A).
    let resolved_b = resolve_project(&db, &clone_b)
        .await
        .expect("resolve clone B");
    assert_eq!(resolved_b.id, resolved_a.id);
    assert_eq!(resolved_b.directory, clone_b_canonical);
    assert_eq!(resolved_b.canonical, clone_a_canonical);

    // Once clone A disappears from disk, resolving clone B promotes clone B to
    // the persisted canonical path.
    fs::remove_dir_all(&clone_a).expect("delete clone A");
    let resolved_b_after_delete = resolve_project(&db, &clone_b)
        .await
        .expect("resolve clone B after deleting clone A");
    assert_eq!(resolved_b_after_delete.id, resolved_a.id);
    assert_eq!(resolved_b_after_delete.directory, clone_b_canonical);
    assert_eq!(resolved_b_after_delete.canonical, clone_b_canonical);

    // A linked git worktree of clone B reports its own directory while keeping
    // clone B as canonical.
    let linked = root.path().join("linked-wt");
    run_git(
        &clone_b,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().expect("utf8 linked worktree path"),
            "HEAD",
        ],
    );
    let linked_canonical = fs::canonicalize(&linked).expect("canonicalize linked worktree");
    let resolved_linked = resolve_project(&db, &linked)
        .await
        .expect("resolve linked worktree");
    assert_eq!(resolved_linked.id, resolved_a.id);
    assert_eq!(resolved_linked.directory, linked_canonical);
    assert_eq!(resolved_linked.canonical, clone_b_canonical);
}
