use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ox_db::Db;
use serde_json::Value;

const MAX_MESSAGE_MATCHES: i64 = 1_000;
const MAX_KEYWORDS: usize = 16;
const MAX_KEYWORD_BYTES: usize = 256;
const MAX_FIELD_BYTES: usize = 256;
const COPY_DIR_PREFIX: &str = "ox-db-analysis-";

const TABLES: &[(&str, &[&str])] = &[
    ("session_v2", &["metadata", "summary_diffs"]),
    ("session_message", &["data"]),
    ("event", &["data"]),
    ("session_inbox", &["payload"]),
    ("session_pending", &["data"]),
    ("mc_memory", &["content"]),
    ("mc_note", &["body"]),
    ("mc_compartments", &["facts", "events"]),
    ("mc_historian_run", &["chunk_ref"]),
    ("mc_dream_run", &["entries_json", "error"]),
    ("job", &["metadata"]),
    ("automation", &["trigger", "action", "state", "last_output"]),
];

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        anyhow::bail!("usage: ox-db-analysis-inspect <copied-ox.db> [keyword ...]");
    };
    let keywords = args.iter().skip(2).take(MAX_KEYWORDS).collect::<Vec<_>>();
    if args.len() - 2 > MAX_KEYWORDS {
        anyhow::bail!("too many keywords; maximum is {MAX_KEYWORDS}");
    }
    for keyword in &keywords {
        if keyword.len() > MAX_KEYWORD_BYTES {
            anyhow::bail!("keyword exceeds {MAX_KEYWORD_BYTES} bytes");
        }
    }
    validate_copy_path(Path::new(path))?;
    let db = Db::open(Path::new(path)).await?;
    let conn = db.acquire().await?;

    println!("META\tpath\t{}", bounded_field(path));
    println!("META\tbytes\t{}", std::fs::metadata(path)?.len());
    let user_version = scalar_i64(&conn, "PRAGMA user_version").await?;
    println!("META\tuser_version\t{user_version}");

    let mut objects = conn
        .prepare(
            "SELECT name, type FROM sqlite_master
             WHERE name NOT LIKE 'sqlite_%'
               AND name NOT LIKE '__turso_internal_fts_%'
             ORDER BY type, name",
        )
        .await?;
    let mut rows = objects.query(()).await?;
    while let Some(row) = rows.next().await? {
        let name: String = row.get(0)?;
        let kind: String = row.get(1)?;
        if kind == "table" {
            let count = scalar_i64(
                &conn,
                &format!(
                    "SELECT count(*) FROM {name_quoted}",
                    name_quoted = quote_ident(&name)
                ),
            )
            .await?;
            println!("TABLE\t{}\t{count}", bounded_field(&name));
        } else {
            println!("OBJECT\t{}\t{}", bounded_field(&kind), bounded_field(&name));
        }
    }

    for (table, columns) in TABLES {
        if !table_exists(&conn, table).await? {
            continue;
        }
        for column in *columns {
            if !column_exists(&conn, table, column).await? {
                continue;
            }
            let table_name = quote_ident(table);
            let column_name = quote_ident(column);
            let sql = format!(
                "SELECT count(*), coalesce(sum(length(CAST({column_name} AS TEXT))), 0), coalesce(max(length(CAST({column_name} AS TEXT))), 0) FROM {table_name}"
            );
            let mut statement = conn.prepare(&sql).await?;
            let row = statement
                .query(())
                .await?
                .next()
                .await?
                .context("payload stats row")?;
            println!(
                "PAYLOAD\t{table}\t{column}\t{}\t{}\t{}",
                row.get::<i64>(0)?,
                row.get::<i64>(1)?,
                row.get::<i64>(2)?,
            );
        }
    }

    for keyword in &keywords {
        let keyword = keyword.as_str();
        let pattern = format!("%{}%", keyword.replace('%', "\\%").replace('_', "\\_"));
        let mut statement = conn
            .prepare(
                "SELECT id, session_id, type, seq, time_created, data
                 FROM session_message
                 WHERE data LIKE ?1 ESCAPE '\\'
                 ORDER BY time_created, seq
                 LIMIT ?2",
            )
            .await?;
        let mut rows = statement
            .query((pattern.as_str(), MAX_MESSAGE_MATCHES))
            .await?;
        while let Some(row) = rows.next().await? {
            let data: String = row.get(5)?;
            println!(
                "MESSAGE\t{}\t{}\t{}\t{}\t{}\t{}",
                bounded_field(keyword),
                bounded_field(&row.get::<String>(0)?),
                bounded_field(&row.get::<String>(1)?),
                bounded_field(&row.get::<String>(2)?),
                row.get::<i64>(3)?,
                row.get::<i64>(4)?,
            );
            println!("MESSAGE_REDACTED\t{}", redact_json(&data));
        }
    }

    let mut sessions = conn
        .prepare(
            "SELECT id, title, directory, parent_id, agent, model, time_created, time_updated
             FROM session_v2 ORDER BY time_updated DESC LIMIT 200",
        )
        .await?;
    let mut rows = sessions.query(()).await?;
    while let Some(row) = rows.next().await? {
        println!(
            "SESSION\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            bounded_field(&row.get::<String>(0)?),
            bounded_field(&row.get::<Option<String>>(1)?.unwrap_or_default()),
            bounded_field(&row.get::<String>(2)?),
            bounded_field(&row.get::<Option<String>>(3)?.unwrap_or_default()),
            bounded_field(&row.get::<Option<String>>(4)?.unwrap_or_default()),
            bounded_field(&row.get::<Option<String>>(5)?.unwrap_or_default()),
            row.get::<i64>(6)?,
            row.get::<i64>(7)?,
        );
    }

    let mut jobs = conn
        .prepare(
            "SELECT id, session_id, kind, title, status, started, completed, metadata, generation
             FROM job ORDER BY started DESC LIMIT 500",
        )
        .await?;
    let mut rows = jobs.query(()).await?;
    while let Some(row) = rows.next().await? {
        println!(
            "JOB\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            bounded_field(&row.get::<String>(0)?),
            bounded_field(&row.get::<String>(1)?),
            bounded_field(&row.get::<String>(2)?),
            bounded_field(&row.get::<String>(3)?),
            bounded_field(&row.get::<String>(4)?),
            row.get::<i64>(5)?,
            row.get::<Option<i64>>(6)?.unwrap_or_default(),
            redact_json(&row.get::<String>(7)?),
            row.get::<i64>(8)?,
        );
    }

    let mut children = conn
        .prepare(
            "SELECT id, parent_id, title, directory, time_created, time_updated
             FROM session_v2 WHERE parent_id IS NOT NULL
             ORDER BY time_created LIMIT 1000",
        )
        .await?;
    let mut rows = children.query(()).await?;
    while let Some(row) = rows.next().await? {
        println!(
            "CHILD\t{}\t{}\t{}\t{}\t{}\t{}",
            bounded_field(&row.get::<String>(0)?),
            bounded_field(&row.get::<String>(1)?),
            bounded_field(&row.get::<Option<String>>(2)?.unwrap_or_default()),
            bounded_field(&row.get::<String>(3)?),
            row.get::<i64>(4)?,
            row.get::<i64>(5)?,
        );
    }

    let mut events = conn
        .prepare(
            "SELECT id, aggregate_id, seq, created, type
             FROM event ORDER BY created, aggregate_id, seq LIMIT 2000",
        )
        .await?;
    let mut rows = events.query(()).await?;
    while let Some(row) = rows.next().await? {
        println!(
            "EVENT\t{}\t{}\t{}\t{}\t{}",
            bounded_field(&row.get::<String>(0)?),
            bounded_field(&row.get::<String>(1)?),
            row.get::<i64>(2)?,
            row.get::<i64>(3)?,
            bounded_field(&row.get::<String>(4)?),
        );
    }

    for (table, columns) in [
        (
            "session_inbox",
            "id, session_id, type, delivery, enqueued_seq, time_created",
        ),
        (
            "session_pending",
            "id, session_id, type, delivery, admitted_seq, time_created",
        ),
    ] {
        if !table_exists(&conn, table).await? {
            continue;
        }
        let mut statement = conn
            .prepare(&format!(
                "SELECT {columns} FROM {} ORDER BY time_created LIMIT 2000",
                quote_ident(table)
            ))
            .await?;
        let mut rows = statement.query(()).await?;
        while let Some(row) = rows.next().await? {
            println!(
                "DELIVERY\t{table}\t{}\t{}\t{}\t{}\t{}\t{}",
                bounded_field(&row.get::<String>(0)?),
                bounded_field(&row.get::<String>(1)?),
                bounded_field(&row.get::<String>(2)?),
                bounded_field(&row.get::<Option<String>>(3)?.unwrap_or_default()),
                row.get::<i64>(4)?,
                row.get::<i64>(5)?,
            );
        }
    }

    Ok(())
}

async fn scalar_i64(conn: &ox_db::turso::Connection, sql: &str) -> Result<i64> {
    let mut statement = conn.prepare(sql).await?;
    let row = statement
        .query(())
        .await?
        .next()
        .await?
        .context("scalar row")?;
    Ok(row.get(0)?)
}

async fn table_exists(conn: &ox_db::turso::Connection, table: &str) -> Result<bool> {
    let mut statement = conn
        .prepare(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'table' AND name = ?1
               AND name NOT LIKE '__turso_internal_fts_%'",
        )
        .await?;
    let row = statement
        .query([table])
        .await?
        .next()
        .await?
        .context("table row")?;
    Ok(row.get::<i64>(0)? > 0)
}

async fn column_exists(conn: &ox_db::turso::Connection, table: &str, column: &str) -> Result<bool> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({})", quote_ident(table)))
        .await?;
    let mut rows = statement.query(()).await?;
    while let Some(row) = rows.next().await? {
        if row.get::<String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn bounded_field(value: &str) -> String {
    let mut bounded = value.chars().take(MAX_FIELD_BYTES).collect::<String>();
    if value.chars().count() > MAX_FIELD_BYTES {
        bounded.push('…');
    }
    bounded
}

fn validate_copy_path(path: &Path) -> Result<()> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("copy database does not exist: {}", path.display()))?;
    let file_name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let parent = canonical.parent().context("copy database has no parent")?;
    let parent_name = parent
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let temp_root = PathBuf::from(
        std::env::var_os("HOME")
            .context("HOME is required to validate the disposable database path")?,
    )
    .join(".ox/tmp")
    .canonicalize()
    .context("$HOME/.ox/tmp must exist to validate the disposable database path")?;
    if file_name != "ox.db"
        || !parent_name.starts_with(COPY_DIR_PREFIX)
        || parent.parent() != Some(temp_root.as_path())
    {
        anyhow::bail!(
            "refusing database outside $HOME/.ox/tmp/{COPY_DIR_PREFIX}<timestamp>/ox.db: {}",
            canonical.display()
        );
    }
    Ok(())
}

fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn redact_json(raw: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(raw) else {
        return format!("<non-json len={}>", raw.len());
    };
    redact_value(&mut value);
    let rendered = value.to_string();
    if rendered.len() > 800 {
        let end = rendered
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= 800)
            .last()
            .unwrap_or(0);
        format!("{}…<truncated>", &rendered[..end])
    } else {
        rendered
    }
}

fn is_secret_key(key: &str) -> bool {
    key.contains("token")
        || key.contains("secret")
        || key.contains("password")
        || key.contains("credential")
        || key.contains("apikey")
        || key.contains("privatekey")
        || key == "authorization"
}

fn redact_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                let lower = key.to_ascii_lowercase().replace(['_', '-'], "");
                if is_secret_key(&lower) {
                    *child = Value::String("<redacted>".to_owned());
                } else {
                    redact_value(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        _ => {}
    }
}
