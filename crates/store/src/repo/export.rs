//! A read-only export of the hub's own content, for taking it out in an open format (FU-0205, ADR-0013 commitment 2).
//!
//! Each table that holds what the operator wrote or the platform recorded is read as JSON, one document per row, in a stable order. The tables that
//! hold only sign-in state (`login_attempts`, `admin_sessions`) and the staff list (`users`) are left out: they are not content and one of them is
//! personal data about the people who sign in (see docs/PERSONAL_DATA.md). Nothing here writes, and no SQL outside this crate reads the tables.

use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Executor, Row};

use crate::Result;

/// The tables of schema `hub` that make up the export, in an order that lists parents before children (a reader that imports line by line
/// meets a row's parents first). Platform definitions and targets come before the tasks and posts that refer to them.
pub const ENTITIES: [&str; 17] = [
    "roadmap_phases",
    "roadmap_items",
    "platform_definitions",
    "platform_targets",
    "tasks",
    "task_dependencies",
    "task_platforms",
    "task_links",
    "posts",
    "post_revisions",
    "platform_instances",
    "delivery_attempts",
    "spend_caps",
    "spend_ledger",
    "settings",
    "audit_log",
    "snapshots",
];

/// Every row of one entity as JSON text, in a stable order (by the JSON text, which starts with the primary key columns of each table).
///
/// # Errors
/// The database refused the read, or `entity` is not one of [`ENTITIES`].
pub async fn rows(conn: &mut PgConnection, entity: &str) -> Result<Vec<String>> {
    // The table name is interpolated, so it must be one of the fixed names above and nothing else.
    let table = ENTITIES.iter().find(|e| **e == entity).ok_or(sqlx::Error::RowNotFound)?;
    let sql = format!("SELECT row_to_json(t)::text AS doc FROM hub.{table} t ORDER BY 1");
    let found = conn.fetch_all(AssertSqlSafe(sql)).await?;
    Ok(found.iter().map(|r| r.get::<String, _>("doc")).collect())
}
