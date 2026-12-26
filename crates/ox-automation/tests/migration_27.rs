use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, ensure};
use ox_automation::action::{ActionContext, Grant, RunTicket};
use ox_automation::scheduler::ClaimedRun;
use ox_automation::store::AutomationStore;
use ox_automation::types::Info;
use ox_db::Db;
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ox-automation-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_info(id: &str, timeout: Option<&str>) -> Result<Info> {
    Ok(serde_json::from_value(json!({
        "id": id, "name": "limited", "projectID": "project", "directory": "/",
        "trigger": {"type": "every", "every": "30m"}, "tz": "UTC",
        "action": {"type": "shell", "command": "echo ok"},
        "status": "active", "runCount": 0, "timeout": timeout,
        "time": {"created": 1, "updated": 1}
    }))?)
}

async fn user_version(db: &Db) -> Result<i64> {
    let conn = db.acquire().await?;
    let mut stmt = conn.prepare("PRAGMA user_version").await?;
    let mut rows = stmt.query(()).await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing version"))?;
    Ok(row.get(0)?)
}

async fn has_timeout_column(db: &Db) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn.prepare("PRAGMA table_info(automation)").await?;
    let mut rows = stmt.query(()).await?;
    while let Some(row) = rows.next().await? {
        let name: String = row.get(1)?;
        let kind: String = row.get(2)?;
        if name == "timeout" {
            ensure!(
                kind.eq_ignore_ascii_case("text"),
                "timeout column should be text, got {kind}"
            );
            return Ok(true);
        }
    }
    Ok(false)
}

async fn has_grant_column(db: &Db) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn.prepare("PRAGMA table_info(automation)").await?;
    let mut rows = stmt.query(()).await?;
    let mut matches = 0;
    while let Some(row) = rows.next().await? {
        if row.get::<String>(1)? == "unattended_grant" {
            anyhow::ensure!(
                row.get::<String>(2)?.eq_ignore_ascii_case("text"),
                "unattended_grant column should be text"
            );
            matches += 1;
        }
    }
    anyhow::ensure!(matches <= 1, "unattended_grant must not be duplicated");
    Ok(matches == 1)
}

#[test]
fn legacy_row_without_grant_fails_closed() -> Result<()> {
    let run = ClaimedRun {
        info: new_info("legacy", None)?,
        late: false,
        fence: None,
    };
    let limits = ox_automation::action::ActionLimits::default();
    let context = ActionContext::new(0, None, &limits);
    assert!(!context.authorized(&RunTicket::new(&run), Grant::Shell));
    assert!(!context.authorized(&RunTicket::new(&run), Grant::Execute));
    Ok(())
}

#[tokio::test]
async fn fresh_database_migrates_to_v30_with_timeout_and_grant_columns() -> Result<()> {
    let db = Db::open_in_memory().await?;
    assert_eq!(user_version(&db).await?, 31);
    assert!(has_timeout_column(&db).await?);
    assert!(has_grant_column(&db).await?);

    let store = AutomationStore::new(&db);
    let info = new_info("fresh", Some("10 minutes"))?;
    store.insert(&info).await?;
    let stored = store.get("fresh").await?.expect("inserted row");
    assert_eq!(stored.timeout.as_deref(), Some("10 minutes"));
    assert_eq!(stored.grant, None);
    assert_eq!(stored.running, None);
    Ok(())
}

#[tokio::test]
async fn v29_rows_upgrade_with_grant_column_only() -> Result<()> {
    let dir = TempDir::new("v29")?;
    let path = dir.path().join("ox.db");
    let path_text = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-utf8 path"))?;
    {
        let database = ox_db::turso::Builder::new_local(path_text)
            .experimental_index_method(true)
            .build()
            .await?;
        let conn = database.connect()?;
        conn.execute_batch(
            "CREATE TABLE automation (
                id text PRIMARY KEY,
                project_id text NOT NULL,
                session_id text,
                directory text NOT NULL,
                name text NOT NULL,
                trigger text NOT NULL,
                tz text NOT NULL,
                action text NOT NULL,
                status text NOT NULL DEFAULT 'active',
                next_due_at integer,
                expires_at integer,
                run_count integer NOT NULL DEFAULT 0,
                failures integer NOT NULL DEFAULT 0,
                last_run_at integer,
                last_message_id text,
                last_outcome text,
                last_output text,
                retry_at integer,
                state text,
                event_position text,
                time_created integer NOT NULL,
                time_updated integer NOT NULL,
                timeout text
            );
             CREATE TABLE session_v2 (
                 id text PRIMARY KEY,
                 agent text
             );
             PRAGMA user_version = 29;",
        )
        .await?;
    }

    let db = Db::open(&path).await?;
    assert_eq!(user_version(&db).await?, 31);
    assert!(has_timeout_column(&db).await?);
    assert!(has_grant_column(&db).await?);
    let store = AutomationStore::new(&db);
    let info = new_info("v29", Some("1 minute"))?;
    store.insert(&info).await?;
    let stored = store.get("v29").await?.expect("v29 row inserted");
    assert_eq!(stored.timeout.as_deref(), Some("1 minute"));
    assert_eq!(stored.grant, None);
    Ok(())
}

#[tokio::test]
async fn v26_rows_upgrade_with_no_timeout_and_accept_new_timeouts() -> Result<()> {
    let dir = TempDir::new("v26")?;
    let path = dir.path().join("ox.db");
    let path_text = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-utf8 path"))?;
    {
        let database = ox_db::turso::Builder::new_local(path_text)
            .experimental_index_method(true)
            .build()
            .await?;
        let conn = database.connect()?;
        conn.execute_batch(
            "CREATE TABLE automation (
                id text PRIMARY KEY,
                project_id text NOT NULL,
                session_id text,
                directory text NOT NULL,
                name text NOT NULL,
                trigger text NOT NULL,
                tz text NOT NULL,
                action text NOT NULL,
                status text NOT NULL DEFAULT 'active',
                next_due_at integer,
                expires_at integer,
                run_count integer NOT NULL DEFAULT 0,
                failures integer NOT NULL DEFAULT 0,
                last_run_at integer,
                last_message_id text,
                last_outcome text,
                last_output text,
                retry_at integer,
                state text,
                event_position text,
                time_created integer NOT NULL,
                time_updated integer NOT NULL
            );
             CREATE TABLE session_v2 (
                 id text PRIMARY KEY,
                 project_id text NOT NULL,
                 directory text NOT NULL,
                 agent text
             );
             INSERT INTO session_v2 (id, project_id, directory, agent)
             VALUES ('owner', 'project', '/', 'apex');
             CREATE TABLE mc_memory (
                id text PRIMARY KEY,
                project text NOT NULL,
                content text NOT NULL,
                category text NOT NULL,
                created_at integer NOT NULL,
                updated_at integer NOT NULL,
                status text NOT NULL DEFAULT 'active',
                archive_reason text,
                verified_at integer NOT NULL DEFAULT 0,
                embedding blob,
                embedding_model text,
                importance real NOT NULL DEFAULT 0,
                seen_count integer NOT NULL DEFAULT 1,
                source text NOT NULL DEFAULT 'manual',
                superseded_by text
            );
            INSERT INTO automation
                (id, project_id, directory, name, trigger, tz, action, status,
                 last_outcome, last_output, time_created, time_updated)
            VALUES
                ('old', 'project', '/', 'legacy', '{\"type\":\"every\",\"every\":\"30m\"}',
                 'UTC', '{\"type\":\"prompt\",\"prompt\":\"report\"}', 'active',
                 'fired', 'old output', 5, 5);
            PRAGMA user_version = 26;",
        )
        .await?;
    }

    let db = Db::open(&path).await?;
    assert_eq!(user_version(&db).await?, 31);
    assert!(has_timeout_column(&db).await?);
    assert!(has_grant_column(&db).await?);
    let store = AutomationStore::new(&db);
    let old = store.get("old").await?.expect("old row remains readable");
    assert_eq!(old.timeout, None);
    assert_eq!(old.running, None);
    assert_eq!(old.last_output.as_deref(), Some("old output"));

    let new_row = new_info("new", Some("1 minute"))?;
    store.insert(&new_row).await?;
    let stored = store.get("new").await?.expect("new row inserted");
    assert_eq!(stored.timeout.as_deref(), Some("1 minute"));
    Ok(())
}
