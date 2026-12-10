//! Filesystem snapshots for session revert, ported from upstream
//! `packages/core/src/snapshot.ts` + the tree operations in
//! `packages/core/src/git.ts` (`tree.capture/files/diff/restore`).
//!
//! A snapshot is a content-addressed git tree in a shadow repository under
//! `<ox_home>/snapshot/<hash(worktree)>`. The shadow repo shares the source
//! repository's object store through `objects/info/alternates`, seeds its
//! index from the source index, and never touches the user's `HEAD`, index,
//! or working-tree status. Tree ids are the snapshot ids persisted on
//! assistant messages (`snapshot.start`/`snapshot.end`).
//!
//! Recorded deviations from upstream (plan D1-D4, ledger 1-5):
//! - No `packObjects`, index rebuild on corruption, oversized-file mtime
//!   cache, `lastCaptures` fingerprint skip, or concurrent-capture merging.
//!   A failed capture degrades to `None` for step capture and to an error
//!   for the explicit stage/restore paths; deleting the store directory is
//!   the recovery for a corrupt store.
//! - The store path omits upstream's `<project>` segment: [`SnapshotStore`]
//!   derives everything from the canonical worktree, which the engine
//!   already knows, and the SHA-256 of that path is unique per worktree.
//! - Empty patches are `diff --git a/<f> b/<f>` (the shape ox's VCS API
//!   already emits) instead of the JS `diff` package's banner format.
//! - Split-index shared files are copied with the seed but not rewritten
//!   with `--no-split-index`; the store config sets `splitIndex = false`
//!   for the operations this module runs.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;

use ox_schema::event::{FileDiff, FileDiffStatus};
use ox_schema::paths::ox_home;
use ox_schema::support::SnapshotId;

/// Upstream `snapshotConfigFile`: included from the store config, owned by
/// opencode/ox entirely, so updates are plain rewrites.
const SNAPSHOT_CONFIG_FILE: &str = "opencode.gitconfig";
const SNAPSHOT_CONFIG_INCLUDE: &str = "[include]\n\tpath = opencode.gitconfig\n";
const SNAPSHOT_CONFIG: &str = "[core]\n\tautocrlf = false\n\tlongpaths = true\n\tsymlinks = true\n\tfsmonitor = false\n\tuntrackedCache = true\n\t# A split index cannot name its shared file once manyFiles skips index checksums.\n\tsplitIndex = false\n[feature]\n\tmanyFiles = true\n[index]\n\tversion = 4\n\tthreads = true\n";

/// Per-command bound. A capture on a large tree legitimately runs `git
/// update-index` over changed files; 30s is generous without letting a
/// wedged git process pin a step forever.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Upstream `maximumUntrackedFileBytes` for snapshot capture.
const MAX_UNTRACKED_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Upstream `VcsPatch.MAX_TOTAL_PATCH_BYTES`.
const MAX_TOTAL_PATCH_BYTES: usize = 10_000_000;
/// Scratch index prefix, swept by age upstream; here leftovers are removed
/// on every use and a stale one never blocks (unique names).
const TEMP_INDEX_PREFIX: &str = "index.ox-";

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> String {
    let n = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{n}", std::process::id())
}

/// Errors the revert layer maps onto wire statuses: [`SnapshotError::Escape`]
/// and [`SnapshotError::Invalid`] are client-visible 400s, everything else is
/// a 500.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// A restore path would escape the worktree.
    #[error("path escapes the project: {0}")]
    Escape(String),
    /// A tree id, tree entry, or scope outside the project.
    #[error("invalid snapshot input: {0}")]
    Invalid(String),
    /// Any other snapshot failure (git spawn/exit, IO, store creation).
    #[error("{0}")]
    Other(String),
}

impl From<anyhow::Error> for SnapshotError {
    fn from(error: anyhow::Error) -> Self {
        SnapshotError::Other(error.to_string())
    }
}

impl From<std::io::Error> for SnapshotError {
    fn from(error: std::io::Error) -> Self {
        SnapshotError::Other(error.to_string())
    }
}

/// One git invocation's kept output. `stdout` is truncated to the caller's
/// cap (byte-wise; callers decoding text use lossy conversion).
struct GitOutput {
    success: bool,
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
    truncated: bool,
}

impl GitOutput {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Drain a pipe to at most `cap` bytes, discarding the rest without storing
/// it. Returns the kept bytes and whether more than `cap` bytes arrived.
async fn drain_capped_stdout(
    pipe: Option<tokio::process::ChildStdout>,
    cap: usize,
) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut src = match pipe {
        Some(pipe) => pipe,
        None => return (Vec::new(), false),
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut overflow = false;
    let mut buf = vec![0u8; 8192];
    loop {
        match src.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                if kept.len() < cap {
                    let room = cap - kept.len();
                    let take = room.min(chunk.len());
                    kept.extend_from_slice(&chunk[..take]);
                    if chunk.len() > take {
                        overflow = true;
                    }
                } else {
                    overflow = true;
                }
            }
        }
    }
    (kept, overflow)
}

async fn drain_capped_stderr(
    pipe: Option<tokio::process::ChildStderr>,
    cap: usize,
) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut src = match pipe {
        Some(pipe) => pipe,
        None => return (Vec::new(), false),
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut overflow = false;
    let mut buf = vec![0u8; 4096];
    loop {
        match src.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                if kept.len() < cap {
                    let room = cap - kept.len();
                    let take = room.min(chunk.len());
                    kept.extend_from_slice(&chunk[..take]);
                    if chunk.len() > take {
                        overflow = true;
                    }
                } else {
                    overflow = true;
                }
            }
        }
    }
    (kept, overflow)
}

/// Run git against an explicit repository (`--git-dir`/`--work-tree`),
/// optionally with `GIT_INDEX_FILE` set and bytes on stdin.
async fn run_git(
    git_dir: &Path,
    worktree: &Path,
    index: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
    cap: usize,
) -> Result<GitOutput> {
    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(worktree)
        .args(args)
        .current_dir(worktree)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let running = async {
        let mut child = command.spawn().context("failed to spawn git")?;
        // Write stdin concurrently with draining stdout/stderr: a large
        // pathspec list against a chatty git must not deadlock on full pipes.
        let stdin_task = match (child.stdin.take(), stdin) {
            (Some(mut pipe), Some(bytes)) => {
                let owned = bytes.to_vec();
                Some(tokio::spawn(async move {
                    let _ = pipe.write_all(&owned).await;
                    drop(pipe);
                }))
            }
            _ => None,
        };
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_task = tokio::spawn(async move { drain_capped_stdout(stdout_pipe, cap).await });
        let stderr_task =
            tokio::spawn(async move { drain_capped_stderr(stderr_pipe, 65_536).await });
        let status = child.wait().await.context("git failed to complete")?;
        let (stdout, out_truncated) = stdout_task.await.unwrap_or((Vec::new(), false));
        let (stderr_bytes, _err_truncated) = stderr_task.await.unwrap_or((Vec::new(), false));
        if let Some(task) = stdin_task {
            let _ = task.await;
        }
        Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>, bool), anyhow::Error>((
            status,
            stdout,
            stderr_bytes,
            out_truncated,
        ))
    };
    let (status, stdout, stderr_bytes, out_truncated) = tokio::time::timeout(GIT_TIMEOUT, running)
        .await
        .context("git command timed out")??;
    // A record cut by the cap must never decode into a truncated path: the
    // cap is sized so legit output fits, and partial trailing records are
    // dropped by `records_of` below.
    Ok(GitOutput {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        truncated: out_truncated,
    })
}

/// Require a git invocation to have succeeded, surfacing its stderr.
fn require(output: GitOutput, what: &str) -> std::result::Result<GitOutput, SnapshotError> {
    if output.success {
        return Ok(output);
    }
    let detail = output.stderr.trim();
    let detail = if detail.is_empty() {
        output.text()
    } else {
        detail.to_owned()
    };
    Err(SnapshotError::Other(format!("{what} failed: {detail}")))
}

/// `:(literal)<path>` pathspec magic: exactly one path, never a pattern.
fn literal_pathspec(file: &str) -> String {
    format!(":(literal){file}")
}

/// Split NUL-terminated git output into owned records. A record cut by the
/// output cap is dropped, never decoded into a truncated path; a non-UTF-8
/// record is rejected outright instead of being lossily mangled.
fn records_of(bytes: &[u8], truncated: bool) -> std::result::Result<Vec<String>, SnapshotError> {
    let mut parts: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
    if truncated {
        parts.pop();
    }
    let mut out = Vec::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        match std::str::from_utf8(part) {
            Ok(text) => out.push(text.to_owned()),
            Err(_) => {
                return Err(SnapshotError::Invalid(format!(
                    "non-UTF-8 path in git output: {}",
                    String::from_utf8_lossy(part)
                )));
            }
        }
    }
    Ok(out)
}

/// True when any ancestor of `target` below `worktree` is a symlink: the
/// lexical containment check alone cannot see through a redirected parent.
fn has_symlink_ancestor(worktree: &Path, target: &Path) -> bool {
    let Ok(mut relative) = target.strip_prefix(worktree) else {
        return true;
    };
    let mut current = worktree.to_path_buf();
    while let Some(first) = relative.components().next() {
        let std::path::Component::Normal(part) = first else {
            return true;
        };
        current.push(part);
        if current
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return true;
        }
        match relative.strip_prefix(part) {
            Ok(rest) => relative = rest,
            Err(_) => return true,
        }
    }
    false
}

fn is_object_id(value: &str) -> bool {
    (40..=64).contains(&value.len()) && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn resolve_path(cwd: &Path, value: &str) -> PathBuf {
    let trimmed = value.trim_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return cwd.to_path_buf();
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

fn worktree_key(worktree: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(worktree.to_string_lossy().as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Lexically normalize `worktree.join(rel)`; `None` when it escapes.
fn contained_path(worktree: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return None;
    }
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut out = worktree.to_path_buf();
    for part in parts {
        out.push(part);
    }
    Some(out)
}

/// Split `git diff` output on `diff --git` boundaries, dropping the partial
/// trailing chunk when the output was capped (upstream `splitGitPatch`).
fn split_git_patch(text: &str, truncated: bool) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 11 <= bytes.len() {
        if &bytes[index..index + 11] == b"diff --git " && (index == 0 || bytes[index - 1] == b'\n')
        {
            starts.push(index);
            index += 11;
        } else {
            index += 1;
        }
    }
    let mut chunks = Vec::new();
    for (position, start) in starts.iter().enumerate() {
        let end = starts.get(position + 1).copied().unwrap_or(text.len());
        chunks.push(&text[*start..end]);
    }
    if truncated {
        chunks.pop();
    }
    chunks
}

/// Parse a C-style quoted path token (upstream `parseQuotedPath`), with
/// git's octal escapes (`\303\251` for a UTF-8 byte pair) decoded to bytes
/// first — upstream's character-wise port mangles those, which the
/// byte-oriented decode below avoids.
fn parse_quoted_path(value: &str) -> Option<(String, usize)> {
    let bytes = value.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut index = 1;
    while index < bytes.len() {
        let byte = bytes[index];
        index += 1;
        if byte == b'"' {
            return String::from_utf8(out).ok().map(|text| (text, index));
        }
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let escape = *bytes.get(index)?;
        index += 1;
        match escape {
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b'0'..=b'7' => {
                let mut value = u32::from(escape - b'0');
                for _ in 0..2 {
                    match bytes.get(index) {
                        Some(next @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(next - b'0');
                            index += 1;
                        }
                        _ => break,
                    }
                }
                out.push(u8::try_from(value).ok()?);
            }
            other => out.push(other),
        }
    }
    None
}

fn file_from_diff_path(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value == "/dev/null" {
        return None;
    }
    let file = if let Some(rest) = value.strip_prefix('"') {
        let _ = rest;
        parse_quoted_path(value).map(|(parsed, _)| parsed)?
    } else {
        value.split('\t').next()?.to_owned()
    };
    let file = file
        .strip_prefix("a/")
        .or_else(|| file.strip_prefix("b/"))
        .unwrap_or(&file);
    Some(file.to_owned())
}

fn file_from_git_header(header: &str) -> Option<String> {
    if let Some(rest) = header.strip_prefix('"') {
        let _ = rest;
        let (first, end) = parse_quoted_path(header)?;
        let second = header[end..].trim_start();
        if second.is_empty() {
            return None;
        }
        if let Some(stripped) = second.strip_prefix('"') {
            let _ = stripped;
            return file_from_diff_path(&format!("\"{second}"));
        }
        let _ = first;
        return file_from_diff_path(second);
    }
    let separator = header.find(" b/")?;
    file_from_diff_path(&header[separator + 1..])
}

fn file_from_patch_chunk(chunk: &str) -> Option<String> {
    for line in chunk.lines() {
        if let Some(rest) = line.strip_prefix("+++ ")
            && let Some(file) = file_from_diff_path(rest)
        {
            return Some(file);
        }
    }
    for line in chunk.lines() {
        if let Some(rest) = line.strip_prefix("--- ")
            && let Some(file) = file_from_diff_path(rest)
        {
            return Some(file);
        }
    }
    let header = chunk.lines().next()?.strip_prefix("diff --git ")?;
    file_from_git_header(header)
}

/// Map per-file chunks by the file they touch (upstream `chunksByFile`).
fn chunks_by_file(text: &str, truncated: bool, fallback: &[String]) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (index, chunk) in split_git_patch(text, truncated).into_iter().enumerate() {
        let Some(file) = file_from_patch_chunk(chunk).or_else(|| fallback.get(index).cloned())
        else {
            continue;
        };
        map.entry(file).or_default().push_str(chunk);
    }
    map
}

/// Header-only patch for binaries and budget-exhausted files. Deviation:
/// git-style header instead of the JS `diff` package banner (see module doc).
fn empty_patch(file: &str) -> String {
    if file.is_empty() {
        return String::new();
    }
    format!("diff --git a/{file} b/{file}\n")
}

/// A snapshot store rooted at one worktree: the shadow git directory plus
/// the source repository whose ignore rules decide what is recorded.
pub struct SnapshotStore {
    worktree: PathBuf,
    git_dir: PathBuf,
    source_git_dir: PathBuf,
    source_common_dir: PathBuf,
    lock: Mutex<()>,
}

/// Process-wide store cache keyed by canonical session directory. Only
/// successful opens are cached, so a repository created mid-session is
/// still discovered by a later step.
static STORES: OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<SnapshotStore>>>> = OnceLock::new();

fn stores() -> &'static std::sync::Mutex<HashMap<PathBuf, Arc<SnapshotStore>>> {
    STORES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Open (creating if needed) the store for `directory`'s repository, or
/// `None` when the directory is not inside a git worktree.
pub async fn store_for(directory: &Path) -> Option<Arc<SnapshotStore>> {
    let canonical = directory.canonicalize().ok()?;
    if let Ok(cache) = stores().lock()
        && let Some(store) = cache.get(&canonical)
    {
        return Some(Arc::clone(store));
    }
    match SnapshotStore::open(&canonical).await {
        Ok(Some(store)) => {
            let arc = Arc::new(store);
            // A concurrent caller may have opened the same repository while
            // this open was in flight; adopt its instance so both callers
            // share one store (and one lock) per repository.
            if let Ok(mut cache) = stores().lock() {
                if let Some(existing) = cache.get(&canonical) {
                    return Some(Arc::clone(existing));
                }
                cache.insert(canonical, Arc::clone(&arc));
            }
            Some(arc)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(directory = %canonical.display(), error = %error, "snapshot store unavailable");
            None
        }
    }
}

impl SnapshotStore {
    /// Discover the repository owning `directory` and open its store.
    /// `None` when `directory` is not in a git worktree.
    pub async fn open(directory: &Path) -> std::result::Result<Option<Self>, SnapshotError> {
        let canonical = match directory.canonicalize() {
            Ok(path) => path,
            Err(_) => return Ok(None),
        };
        let probe = Command::new("git")
            .arg("-C")
            .arg(&canonical)
            .args([
                "rev-parse",
                "--git-dir",
                "--git-common-dir",
                "--show-toplevel",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        let Ok(probe) = probe else {
            return Ok(None);
        };
        if !probe.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&probe.stdout).into_owned();
        let mut lines = text.lines();
        let (Some(git_dir_line), Some(common_line)) = (lines.next(), lines.next()) else {
            return Ok(None);
        };
        if git_dir_line.trim().is_empty() || common_line.trim().is_empty() {
            return Ok(None);
        }
        let source_git_dir = resolve_path(&canonical, git_dir_line);
        let source_common_dir = resolve_path(&canonical, common_line);
        let top = lines.next().unwrap_or("").trim();
        let worktree_raw = if top.is_empty() {
            canonical.clone()
        } else {
            resolve_path(&canonical, top)
        };
        let worktree = worktree_raw.canonicalize().unwrap_or(worktree_raw);
        let git_dir = ox_home().join("snapshot").join(worktree_key(&worktree));
        let store = SnapshotStore {
            worktree,
            git_dir: git_dir.clone(),
            source_git_dir,
            source_common_dir,
            lock: Mutex::new(()),
        };
        store.ensure_store().await?;
        Ok(Some(store))
    }

    /// The canonical worktree root snapshots are scoped to.
    #[must_use]
    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    async fn ensure_store(&self) -> std::result::Result<(), SnapshotError> {
        if self.git_dir.join("HEAD").exists() {
            self.ensure_config().await;
            return Ok(());
        }
        if let Some(parent) = self.git_dir.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let temp = {
            let mut name = self.git_dir.clone().into_os_string();
            name.push(format!(".init-{}", unique_suffix()));
            PathBuf::from(name)
        };
        let result = self.init_store(&temp).await;
        let outcome = match result {
            Ok(()) => match tokio::fs::rename(&temp, &self.git_dir).await {
                Ok(()) => Ok(()),
                Err(error) if self.git_dir.join("HEAD").exists() => {
                    let _ = error;
                    Ok(())
                }
                Err(error) => Err(error.into()),
            },
            Err(error) => Err(error),
        };
        let _ = tokio::fs::remove_dir_all(&temp).await;
        outcome
    }

    async fn init_store(&self, dir: &Path) -> std::result::Result<(), SnapshotError> {
        tokio::fs::create_dir_all(dir).await?;
        let output = run_git(dir, &self.worktree, None, &["init"], None, 65_536).await?;
        require(output, "git init")?;
        tokio::fs::write(dir.join(SNAPSHOT_CONFIG_FILE), SNAPSHOT_CONFIG).await?;
        let config_path = dir.join("config");
        let current = tokio::fs::read_to_string(&config_path)
            .await
            .unwrap_or_default();
        if !current.contains(SNAPSHOT_CONFIG_INCLUDE) {
            let separator = if current.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            tokio::fs::write(
                &config_path,
                format!("{current}{separator}{SNAPSHOT_CONFIG_INCLUDE}"),
            )
            .await?;
        }
        let info_dir = dir.join("objects").join("info");
        tokio::fs::create_dir_all(&info_dir).await?;
        let alternates = self.source_common_dir.join("objects");
        tokio::fs::write(
            info_dir.join("alternates"),
            format!("{}\n", alternates.display()),
        )
        .await?;
        // Seed the index from the source (best effort, upstream semantics):
        // a failure leaves an empty index and the first capture rehashes.
        let source_index = self.source_git_dir.join("index");
        let seeded = async {
            tokio::fs::copy(&source_index, dir.join("index")).await?;
            if let Ok(entries) = tokio::fs::read_dir(&self.source_git_dir).await {
                let mut entries = entries;
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with("sharedindex.") {
                        let _ =
                            tokio::fs::copy(source_index.with_file_name(&name), dir.join(&name))
                                .await;
                    }
                }
            }
            Ok::<(), std::io::Error>(())
        }
        .await;
        if seeded.is_err() {
            let _ = tokio::fs::remove_file(dir.join("index")).await;
        }
        Ok(())
    }

    /// Rewrite the included config when an older store still carries a
    /// different one (upstream `ensureSnapshotConfig`); best effort.
    async fn ensure_config(&self) {
        let file = self.git_dir.join(SNAPSHOT_CONFIG_FILE);
        let current = tokio::fs::read_to_string(&file).await.ok();
        if current.as_deref() == Some(SNAPSHOT_CONFIG) {
            return;
        }
        let temp = self
            .git_dir
            .join(format!("{SNAPSHOT_CONFIG_FILE}.{}", unique_suffix()));
        if tokio::fs::write(&temp, SNAPSHOT_CONFIG).await.is_ok() {
            let _ = tokio::fs::rename(&temp, &file).await;
            let _ = tokio::fs::remove_file(&temp).await;
        }
    }

    /// The scope `directory` carves out of the worktree (`"."` at the root).
    fn scope_of(&self, directory: &Path) -> std::result::Result<String, SnapshotError> {
        let canonical = directory
            .canonicalize()
            .map_err(|error| SnapshotError::Other(error.to_string()))?;
        let relative = canonical.strip_prefix(&self.worktree).map_err(|_| {
            SnapshotError::Invalid(format!(
                "location {} is outside the project {}",
                canonical.display(),
                self.worktree.display()
            ))
        })?;
        if relative.as_os_str().is_empty() {
            return Ok(".".to_owned());
        }
        Ok(relative.to_string_lossy().replace('\\', "/"))
    }

    async fn prepare_temp_index(&self) -> std::result::Result<PathBuf, SnapshotError> {
        let temp = self.git_dir.join(format!(
            "{TEMP_INDEX_PREFIX}{}-{}",
            id_now_millis(),
            unique_suffix()
        ));
        let current = self.git_dir.join("index");
        if current.exists() {
            if tokio::fs::hard_link(&current, &temp).await.is_err() {
                tokio::fs::copy(&current, &temp).await?;
            }
        }
        Ok(temp)
    }

    async fn install_temp_index(&self, temp: &Path) {
        let current = self.git_dir.join("index");
        for attempt in 0..3 {
            match tokio::fs::rename(temp, &current).await {
                Ok(()) => return,
                Err(_) if attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(_) => return,
            }
        }
    }

    /// Paths in `paths` that the source repository ignores.
    async fn ignored(
        &self,
        paths: &[String],
    ) -> std::result::Result<HashSet<String>, SnapshotError> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let mut stdin = paths.join("\0");
        stdin.push('\0');
        let output = run_git(
            &self.source_git_dir,
            &self.worktree,
            None,
            &["check-ignore", "--no-index", "--stdin", "-z"],
            Some(stdin.as_bytes()),
            MAX_TOTAL_PATCH_BYTES,
        )
        .await?;
        // Exit 1: none of the paths are ignored.
        if !output.success && output.code != Some(1) {
            return Err(SnapshotError::Other(format!(
                "check-ignore failed: {}",
                output.stderr.trim()
            )));
        }
        Ok(records_of(&output.stdout, output.truncated)?
            .into_iter()
            .collect())
    }

    /// Capture the current state of `directory`'s scope as a tree id.
    pub async fn capture(
        &self,
        directory: &Path,
    ) -> std::result::Result<SnapshotId, SnapshotError> {
        let scope = self.scope_of(directory)?;
        let _guard = self.lock.lock().await;
        let temp = self.prepare_temp_index().await?;
        let result = self.capture_with_index(&scope, &temp).await;
        match &result {
            Ok(_) => self.install_temp_index(&temp).await,
            Err(_) => {
                let _ = tokio::fs::remove_file(&temp).await;
            }
        }
        result
    }

    /// Best-effort capture for step boundaries: failures degrade to `None`
    /// (upstream `capture() -> undefined`) and never block a step.
    pub async fn capture_option(&self, directory: &Path) -> Option<SnapshotId> {
        match self.capture(directory).await {
            Ok(id) => Some(id),
            Err(error) => {
                tracing::warn!(error = %error, "snapshot capture failed; step proceeds without a snapshot");
                None
            }
        }
    }

    async fn capture_with_index(
        &self,
        scope: &str,
        index: &Path,
    ) -> std::result::Result<SnapshotId, SnapshotError> {
        let exclude_from = {
            let candidate = self.source_common_dir.join("info").join("exclude");
            candidate.exists().then_some(candidate)
        };
        let tracked = self
            .list_changes(scope, index, exclude_from.as_deref(), true)
            .await?;
        let untracked = self
            .list_changes(scope, index, exclude_from.as_deref(), false)
            .await?;
        let mut candidates: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for file in tracked.iter().chain(untracked.iter()) {
            if seen.insert(file.clone()) {
                candidates.push(file.clone());
            }
        }
        if !candidates.is_empty() {
            let excluded = self.ignored(&candidates).await?;
            let mut oversized: HashSet<String> = HashSet::new();
            for file in &untracked {
                if excluded.contains(file) {
                    continue;
                }
                if let Ok(metadata) = tokio::fs::metadata(self.worktree.join(file)).await
                    && metadata.is_file()
                    && metadata.len() > MAX_UNTRACKED_FILE_BYTES
                {
                    oversized.insert(file.clone());
                }
            }
            let removed: Vec<&String> = tracked
                .iter()
                .filter(|file| excluded.contains(*file))
                .collect();
            if !removed.is_empty() {
                let stdin = nul_joined(&removed);
                let output = run_git(
                    &self.git_dir,
                    &self.worktree,
                    Some(index),
                    &["update-index", "--force-remove", "-z", "--stdin"],
                    Some(&stdin),
                    65_536,
                )
                .await?;
                require(output, "update-index --force-remove")?;
            }
            let mut added: Vec<String> = candidates
                .iter()
                .filter(|file| !excluded.contains(*file) && !oversized.contains(*file))
                .cloned()
                .collect();
            for file in &tracked {
                if !excluded.contains(file) && self.worktree.join(file).join(".git").exists() {
                    // Embedded repository: update-index records the gitlink
                    // (and drops the tracked file it replaced).
                    if !added.contains(file) {
                        added.push(file.clone());
                    }
                }
            }
            if !added.is_empty() {
                let stdin = nul_joined(added.iter().collect::<Vec<_>>().as_slice());
                let output = run_git(
                    &self.git_dir,
                    &self.worktree,
                    Some(index),
                    &[
                        "update-index",
                        "--add",
                        "--remove",
                        "--replace",
                        "-z",
                        "--stdin",
                    ],
                    Some(&stdin),
                    65_536,
                )
                .await?;
                require(output, "update-index --add")?;
            }
        }
        let output = run_git(
            &self.git_dir,
            &self.worktree,
            Some(index),
            &["write-tree"],
            None,
            65_536,
        )
        .await?;
        let output = require(output, "write-tree")?;
        let tree = output.text().trim().to_owned();
        if !is_object_id(&tree) {
            return Err(SnapshotError::Invalid(format!("invalid tree id: {tree}")));
        }
        Ok(tree)
    }

    async fn list_changes(
        &self,
        scope: &str,
        index: &Path,
        exclude_from: Option<&Path>,
        tracked_only: bool,
    ) -> std::result::Result<Vec<String>, SnapshotError> {
        let literal = literal_pathspec(scope);
        let (args, what): (Vec<String>, &str) = if tracked_only {
            (
                vec![
                    "diff-files".to_owned(),
                    "--name-only".to_owned(),
                    "-z".to_owned(),
                    "--".to_owned(),
                    literal,
                ],
                "diff-files",
            )
        } else {
            let mut args = vec!["ls-files".to_owned(), "--others".to_owned()];
            if let Some(exclude) = exclude_from {
                args.push(format!("--exclude-from={}", exclude.display()));
            }
            args.extend(
                ["--exclude-standard", "-z", "--"]
                    .iter()
                    .map(|part| part.to_string()),
            );
            args.push(literal);
            (args, "ls-files")
        };
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run_git(
            &self.git_dir,
            &self.worktree,
            Some(index),
            &refs,
            None,
            MAX_TOTAL_PATCH_BYTES,
        )
        .await?;
        let output = require(output, what)?;
        Ok(records_of(&output.stdout, output.truncated)?
            .into_iter()
            .map(|file| file.trim_end_matches('/').to_owned())
            .collect())
    }

    /// Project-relative paths changed between two trees, minus ignored ones.
    pub async fn files(
        &self,
        from: &SnapshotId,
        to: &SnapshotId,
    ) -> std::result::Result<Vec<String>, SnapshotError> {
        if !is_object_id(from) || !is_object_id(to) {
            return Err(SnapshotError::Invalid(format!(
                "invalid tree id in files diff: {from} {to}"
            )));
        }
        let output = run_git(
            &self.git_dir,
            &self.worktree,
            None,
            &["diff", "--name-only", "--no-renames", "-z", from, to],
            None,
            MAX_TOTAL_PATCH_BYTES,
        )
        .await?;
        let output = require(output, "diff --name-only")?;
        let changed = records_of(&output.stdout, output.truncated)?;
        if changed.is_empty() {
            return Ok(Vec::new());
        }
        let skipped = self.ignored(&changed).await?;
        Ok(changed
            .into_iter()
            .filter(|file| !skipped.contains(file))
            .collect())
    }

    /// Structured per-file diffs between two trees for `paths` (all paths
    /// when empty). Ignored paths are dropped from the result.
    pub async fn diff(
        &self,
        from: &SnapshotId,
        to: &SnapshotId,
        paths: &[String],
    ) -> std::result::Result<Vec<FileDiff>, SnapshotError> {
        if !is_object_id(from) || !is_object_id(to) {
            return Err(SnapshotError::Invalid(format!(
                "invalid tree id in diff: {from} {to}"
            )));
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let _guard = self.lock.lock().await;
        self.diff_locked(from, to, paths).await
    }

    async fn diff_locked(
        &self,
        from: &SnapshotId,
        to: &SnapshotId,
        paths: &[String],
    ) -> std::result::Result<Vec<FileDiff>, SnapshotError> {
        let mut tail: Vec<String> = vec![
            "--no-renames".to_owned(),
            from.clone(),
            to.clone(),
            "--".to_owned(),
        ];
        tail.extend(paths.iter().cloned());
        let tail_refs: Vec<&str> = tail.iter().map(String::as_str).collect();

        let mut names_args = vec!["--literal-pathspecs", "diff", "--name-status", "-z"];
        names_args.extend(tail_refs.iter().copied());
        let names = require(
            run_git(
                &self.git_dir,
                &self.worktree,
                None,
                &names_args,
                None,
                MAX_TOTAL_PATCH_BYTES,
            )
            .await?,
            "diff --name-status",
        )?;

        let mut numbers_args = vec!["--literal-pathspecs", "diff", "--numstat", "-z"];
        numbers_args.extend(tail_refs.iter().copied());
        let numbers = require(
            run_git(
                &self.git_dir,
                &self.worktree,
                None,
                &numbers_args,
                None,
                MAX_TOTAL_PATCH_BYTES,
            )
            .await?,
            "diff --numstat",
        )?;

        let mut patch_args = vec![
            "--literal-pathspecs",
            "-c",
            "core.quotepath=false",
            "diff",
            "--no-ext-diff",
            "--unified=3",
        ];
        patch_args.extend(tail_refs.iter().copied());
        let patch = require(
            run_git(
                &self.git_dir,
                &self.worktree,
                None,
                &patch_args,
                None,
                MAX_TOTAL_PATCH_BYTES,
            )
            .await?,
            "diff patch",
        )?;

        let statuses = records_of(&names.stdout, names.truncated)?;
        let mut files: Vec<(String, FileDiffStatus)> = Vec::new();
        let mut index = 0;
        while index + 1 < statuses.len() {
            let code = &statuses[index];
            let file = &statuses[index + 1];
            index += 2;
            let status = match code.chars().next() {
                Some(letter) => FileDiffStatus::from(letter),
                None => continue,
            };
            files.push((file.clone(), status));
        }

        let mut stats: HashMap<String, (u64, u64, bool)> = HashMap::new();
        for entry in records_of(&numbers.stdout, numbers.truncated)? {
            let mut parts = entry.splitn(3, '\t');
            let (Some(additions), Some(deletions), Some(file)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let binary = additions == "-" || deletions == "-";
            stats.insert(
                file.to_owned(),
                (count(additions), count(deletions), binary),
            );
        }

        let fallback: Vec<String> = files.iter().map(|(file, _)| file.clone()).collect();
        let patches = chunks_by_file(&patch.text(), patch.truncated, &fallback);
        let mut diffs: Vec<FileDiff> = files
            .into_iter()
            .map(|(file, status)| {
                let (additions, deletions, binary) =
                    stats.get(&file).copied().unwrap_or((0, 0, false));
                FileDiff {
                    patch: if binary {
                        String::new()
                    } else {
                        patches
                            .get(&file)
                            .cloned()
                            .unwrap_or_else(|| empty_patch(&file))
                    },
                    file,
                    additions,
                    deletions,
                    status,
                    more: None,
                }
            })
            .collect();
        if !diffs.is_empty() {
            let changed: Vec<String> = diffs.iter().map(|diff| diff.file.clone()).collect();
            let skipped = self.ignored(&changed).await?;
            diffs.retain(|diff| !skipped.contains(&diff.file));
        }
        Ok(diffs)
    }

    /// Restore each `(path, tree)`: paths present in their tree are checked
    /// out, absent paths are removed, everything else is untouched. A path
    /// escaping the worktree is rejected before anything is written.
    pub async fn restore(
        &self,
        files: &[(String, SnapshotId)],
    ) -> std::result::Result<(), SnapshotError> {
        for (_, tree) in files {
            if !is_object_id(tree) {
                return Err(SnapshotError::Invalid(format!("invalid tree id: {tree}")));
            }
        }
        for (file, _) in files {
            if contained_path(&self.worktree, file).is_none() {
                return Err(SnapshotError::Escape(file.clone()));
            }
        }
        if files.is_empty() {
            return Ok(());
        }
        let _guard = self.lock.lock().await;
        // Group by tree, preserving first-seen order.
        let mut groups: Vec<(SnapshotId, Vec<String>)> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        for (file, tree) in files {
            match positions.get(tree) {
                Some(&index) => groups[index].1.push(file.clone()),
                None => {
                    positions.insert(tree.clone(), groups.len());
                    groups.push((tree.clone(), vec![file.clone()]));
                }
            }
        }
        let mut checkouts: Vec<(SnapshotId, Vec<String>)> = Vec::new();
        let mut absent: Vec<String> = Vec::new();
        for (tree, group) in &groups {
            let present = self.paths_in_tree(tree, group).await?;
            let present_files: Vec<String> = group
                .iter()
                .filter(|file| present.contains(*file))
                .cloned()
                .collect();
            absent.extend(
                group
                    .iter()
                    .filter(|file| !present.contains(*file))
                    .cloned(),
            );
            if !present_files.is_empty() {
                checkouts.push((tree.clone(), present_files));
            }
        }
        if !checkouts.is_empty() {
            let temp = self.prepare_temp_index().await?;
            let mut result: std::result::Result<(), SnapshotError> = Ok(());
            for (tree, present) in &checkouts {
                let stdin_paths: Vec<String> =
                    present.iter().map(|file| literal_pathspec(file)).collect();
                let stdin = nul_joined(stdin_paths.iter().collect::<Vec<_>>().as_slice());
                let output = run_git(
                    &self.git_dir,
                    &self.worktree,
                    Some(&temp),
                    &[
                        "checkout",
                        tree,
                        "--pathspec-from-file=-",
                        "--pathspec-file-nul",
                    ],
                    Some(&stdin),
                    65_536,
                )
                .await?;
                match require(output, "checkout") {
                    Ok(_) => {}
                    Err(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }
            match &result {
                Ok(()) => self.install_temp_index(&temp).await,
                Err(_) => {
                    let _ = tokio::fs::remove_file(&temp).await;
                }
            }
            result?;
        }
        // Removals last: a failing removal must not stop checked-out files
        // from being restored (upstream order). Deletion goes through the
        // normalized contained path and refuses symlink parents and
        // directory targets, so a crafted snapshot cannot widen the blast
        // radius beyond the one file it names.
        for file in &absent {
            let Some(target) = contained_path(&self.worktree, file) else {
                return Err(SnapshotError::Escape(file.clone()));
            };
            if has_symlink_ancestor(&self.worktree, &target) {
                return Err(SnapshotError::Escape(file.clone()));
            }
            match tokio::fs::symlink_metadata(&target).await {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    return Err(SnapshotError::Invalid(format!(
                        "refusing to remove directory targeted by revert: {file}"
                    )));
                }
                Ok(_) => {
                    tokio::fs::remove_file(&target).await?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn paths_in_tree(
        &self,
        tree: &SnapshotId,
        files: &[String],
    ) -> std::result::Result<HashSet<String>, SnapshotError> {
        let mut args: Vec<String> = vec![
            "ls-tree".to_owned(),
            "-z".to_owned(),
            tree.clone(),
            "--".to_owned(),
        ];
        args.extend(files.iter().map(|file| literal_pathspec(file)));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run_git(
            &self.git_dir,
            &self.worktree,
            None,
            &refs,
            None,
            MAX_TOTAL_PATCH_BYTES,
        )
        .await?;
        let output = require(output, "ls-tree")?;
        let mut present = HashSet::new();
        for record in records_of(&output.stdout, output.truncated)? {
            let Some((meta, path)) = record.split_once('\t') else {
                return Err(SnapshotError::Invalid(format!(
                    "invalid tree entry: {record}"
                )));
            };
            let mut parts = meta.split_whitespace();
            let valid = parts
                .next()
                .is_some_and(|mode| mode.chars().all(|c| c.is_ascii_digit()))
                && parts
                    .next()
                    .is_some_and(|kind| kind.chars().all(|c| c.is_ascii_alphabetic()))
                && parts.next().is_some_and(is_object_id)
                && parts.next().is_none();
            if !valid {
                return Err(SnapshotError::Invalid(format!(
                    "invalid tree entry: {record}"
                )));
            }
            present.insert(path.to_owned());
        }
        Ok(present)
    }
}

fn nul_joined<'a>(paths: &[&'a String]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        out.push_str(path);
        out.push('\0');
    }
    out.into_bytes()
}

fn count(value: &str) -> u64 {
    if value == "-" {
        return 0;
    }
    value.parse::<u64>().unwrap_or(0)
}

fn id_now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .expect("spawn git fixture");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write(dir: &Path, rel: &str, content: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture parent dir");
        }
        std::fs::write(path, content).expect("fixture write");
    }

    /// A temp repo with `a.txt` committed; returns (root, committed tree via
    /// a store) — callers open their own store so each test is isolated by
    /// its unique directory.
    async fn fixture() -> (PathBuf, Arc<SnapshotStore>) {
        static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("ox-snapshot-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        fixture_git(&root, &["init", "-q"]);
        fixture_git(&root, &["config", "user.email", "test@ox.invalid"]);
        fixture_git(&root, &["config", "user.name", "ox test"]);
        fixture_git(&root, &["config", "commit.gpgsign", "false"]);
        write(&root, "a.txt", "one\n");
        fixture_git(&root, &["add", "."]);
        fixture_git(&root, &["commit", "-q", "-m", "init"]);
        let store = SnapshotStore::open(&root)
            .await
            .expect("open fixture store")
            .expect("fixture is a git repository");
        (root, Arc::new(store))
    }

    #[tokio::test]
    async fn capture_is_stable_on_empty_repo() {
        let (root, store) = fixture().await;
        let first = store.capture(&root).await.expect("first capture");
        let second = store.capture(&root).await.expect("second capture");
        assert_eq!(
            first, second,
            "unchanged worktree must capture the same tree"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ignored_changes_do_not_move_the_tree() {
        let (root, store) = fixture().await;
        write(&root, ".gitignore", "ignored.log\n");
        write(&root, "ignored.log", "v1\n");
        let before = store.capture(&root).await.expect("capture before");
        write(&root, "ignored.log", "v2 changed\n");
        let after = store.capture(&root).await.expect("capture after");
        assert_eq!(
            before, after,
            "ignored file changes must not enter snapshots"
        );
        write(&root, "a.txt", "two\n");
        let changed = store.capture(&root).await.expect("capture tracked change");
        assert_ne!(before, changed, "tracked change must move the tree");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn files_lists_only_real_changes() {
        let (root, store) = fixture().await;
        write(&root, ".gitignore", "*.log\n");
        write(&root, "a.txt", "one\n");
        let from = store.capture(&root).await.expect("capture from");
        write(&root, "a.txt", "two\n");
        write(&root, "noise.log", "ignored\n");
        let to = store.capture(&root).await.expect("capture to");
        let files = store.files(&from, &to).await.expect("files diff");
        assert_eq!(files, vec!["a.txt".to_owned()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn diff_reports_the_changed_file() {
        let (root, store) = fixture().await;
        let from = store.capture(&root).await.expect("capture from");
        write(&root, "a.txt", "two\n");
        let to = store.capture(&root).await.expect("capture to");
        let diffs = store
            .diff(&from, &to, &["a.txt".to_owned()])
            .await
            .expect("diff");
        assert_eq!(diffs.len(), 1, "exactly one file changed");
        let diff = &diffs[0];
        assert_eq!(diff.file, "a.txt");
        assert_eq!(diff.status, FileDiffStatus::Modified);
        assert!(
            diff.additions >= 1,
            "additions must count the new line, got {diff:?}"
        );
        assert!(
            diff.patch.contains("+two"),
            "patch must carry the new content: {}",
            diff.patch
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn restore_recreates_deletes_and_rejects_escape() {
        let (root, store) = fixture().await;
        let base = store.capture(&root).await.expect("capture base");
        write(&root, "a.txt", "changed\n");
        write(&root, "b.txt", "new\n");
        let _later = store.capture(&root).await.expect("capture later");
        store
            .restore(&[
                ("a.txt".to_owned(), base.clone()),
                ("b.txt".to_owned(), base.clone()),
            ])
            .await
            .expect("restore to base");
        let restored = std::fs::read_to_string(root.join("a.txt")).expect("a.txt restored");
        assert_eq!(restored, "one\n");
        assert!(
            !root.join("b.txt").exists(),
            "b.txt absent from base tree must be removed"
        );
        let escape = store.restore(&[("../evil.txt".to_owned(), base)]).await;
        assert!(
            matches!(escape, Err(SnapshotError::Escape(_))),
            "escaping path must be rejected, got {escape:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
