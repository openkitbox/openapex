//! Focused unit tests for workspace path resolution (`ox_core::home_paths`).

use std::path::{Path, PathBuf};

use ox_core::home_paths::{resolve_with_home, resolve_workspace_path};

#[test]
fn expands_tilde_and_tilde_subpath() {
    let base = Path::new("/workspace/project");
    let home = Path::new("/Users/tester");

    assert_eq!(
        resolve_with_home(base, "~", home),
        PathBuf::from("/Users/tester")
    );
    assert_eq!(
        resolve_with_home(base, "~/sub/file.rs", home),
        PathBuf::from("/Users/tester/sub/file.rs")
    );
    assert_eq!(
        resolve_with_home(base, "~//sub/file.rs", home),
        PathBuf::from("/Users/tester/sub/file.rs")
    );
}

#[test]
fn does_not_expand_tilde_user() {
    let base = Path::new("/workspace/project");
    let home = Path::new("/Users/tester");

    assert_eq!(
        resolve_with_home(base, "~other", home),
        PathBuf::from("/workspace/project/~other")
    );
    assert_eq!(
        resolve_with_home(base, "~other/secret.txt", home),
        PathBuf::from("/workspace/project/~other/secret.txt")
    );
}

#[test]
fn resolves_absolute_and_relative_paths() {
    let base = Path::new("/workspace/project");
    let home = Path::new("/Users/tester");

    assert_eq!(
        resolve_with_home(base, "/etc/hosts", home),
        PathBuf::from("/etc/hosts")
    );
    assert_eq!(
        resolve_with_home(base, "src/lib.rs", home),
        PathBuf::from("/workspace/project/src/lib.rs")
    );
    assert_eq!(
        resolve_with_home(base, "", home),
        PathBuf::from("/workspace/project")
    );
}

#[test]
fn normalizes_curdir_components_without_canonicalizing() {
    let base = Path::new("/workspace/project");
    let home = Path::new("/Users/tester");

    assert_eq!(
        resolve_with_home(base, "sub/.", home),
        PathBuf::from("/workspace/project/sub")
    );
    assert_eq!(
        resolve_with_home(base, "./sub/./nested/./file.rs", home),
        PathBuf::from("/workspace/project/sub/nested/file.rs")
    );
    assert_eq!(
        resolve_with_home(base, "/nonexistent/./dir/.", home),
        PathBuf::from("/nonexistent/dir")
    );
    assert_eq!(
        resolve_with_home(base, "~/./sub/.", home),
        PathBuf::from("/Users/tester/sub")
    );
    assert_eq!(
        resolve_with_home(Path::new("."), ".", home),
        PathBuf::from(".")
    );
    assert_eq!(
        resolve_with_home(Path::new(""), "", home),
        PathBuf::from(".")
    );
    // Non-existent paths and `..` segments are preserved verbatim (no canonicalize).
    assert_eq!(
        resolve_with_home(base, "a/../b", home),
        PathBuf::from("/workspace/project/a/../b")
    );
}

#[test]
fn resolve_workspace_path_uses_user_home() {
    let base = Path::new("/workspace/project");
    let expected_home = ox_core::config::user_home();

    assert_eq!(resolve_workspace_path(base, "~"), expected_home);
    assert_eq!(
        resolve_workspace_path(base, "~/docs/."),
        expected_home.join("docs")
    );
}
