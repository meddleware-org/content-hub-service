//! Operators seen by the admin API: only the identity provider's subject and a display name.

use serde::Serialize;
use sqlx::PgConnection;
use time::OffsetDateTime;

use crate::Result;

/// A person who has signed in to the admin interface.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct User {
    /// The identity provider's subject.
    pub subject: String,
    /// The name shown.
    pub display_name: String,
    /// When they first signed in.
    #[serde(with = "content_hub_core::ts")]
    pub first_seen_at: OffsetDateTime,
    /// When they last signed in.
    #[serde(with = "content_hub_core::ts")]
    pub last_seen_at: OffsetDateTime,
}

/// Create or refresh the operator's row (on every authenticated request; cheap, one row).
pub async fn touch(conn: &mut PgConnection, subject: &str, display_name: &str) -> Result<User> {
    Ok(sqlx::query_as!(
        User,
        r#"INSERT INTO hub.users (subject, display_name) VALUES ($1, $2)
           ON CONFLICT (subject) DO UPDATE SET display_name = EXCLUDED.display_name, last_seen_at = now()
           RETURNING subject, display_name, first_seen_at, last_seen_at"#,
        subject,
        display_name
    )
    .fetch_one(conn)
    .await?)
}
