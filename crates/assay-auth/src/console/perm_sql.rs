//! [`PermStore`] over the same Postgres and SQLite console stores.

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::perm_store::{ActionGrant, AgentDetails, AuditSearch, PermStore, StagedChange};
use super::store::AuditRecord;

enum Arg {
    Text(String),
    Num(f64),
}

fn like_pattern(raw: &str) -> String {
    let mut out = String::from("%");
    for c in raw.to_lowercase().chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// The WHERE clause (with `?` placeholders) and binds for an audit search.
fn audit_where(tenant_id: &str, s: &AuditSearch) -> (String, Vec<Arg>) {
    let mut sql = String::from("tenant_id = ?");
    let mut args = vec![Arg::Text(tenant_id.to_string())];
    if let Some(since) = s.since {
        sql.push_str(" AND last_at >= ?");
        args.push(Arg::Num(since));
    }
    if let Some(until) = s.until {
        sql.push_str(" AND created_at < ?");
        args.push(Arg::Num(until));
    }
    if let Some(actor) = &s.actor {
        sql.push_str(
            " AND (LOWER(actor) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(agent_did, '')) LIKE ? ESCAPE '\\')",
        );
        args.push(Arg::Text(like_pattern(actor)));
        args.push(Arg::Text(like_pattern(actor)));
    }
    match s.actor_kind.as_deref() {
        Some("human") => sql.push_str(" AND actor LIKE 'user:%'"),
        Some("agent") => sql.push_str(" AND actor NOT LIKE 'user:%'"),
        _ => {}
    }
    if !s.actions.is_empty() {
        let marks = vec!["?"; s.actions.len()].join(", ");
        sql.push_str(&format!(" AND action IN ({marks})"));
        args.extend(s.actions.iter().cloned().map(Arg::Text));
    }
    if let Some(outcome) = &s.outcome {
        sql.push_str(" AND outcome = ?");
        args.push(Arg::Text(outcome.clone()));
    }
    if let Some(target) = &s.target {
        sql.push_str(
            " AND (LOWER(COALESCE(subject, '')) LIKE ? ESCAPE '\\' OR LOWER(detail) LIKE ? ESCAPE '\\')",
        );
        args.push(Arg::Text(like_pattern(target)));
        args.push(Arg::Text(like_pattern(target)));
    }
    if let Some(text) = &s.text {
        sql.push_str(
            " AND (LOWER(id) LIKE ? ESCAPE '\\' OR LOWER(actor) LIKE ? ESCAPE '\\' \
             OR LOWER(COALESCE(agent_did, '')) LIKE ? ESCAPE '\\' \
             OR LOWER(COALESCE(subject, '')) LIKE ? ESCAPE '\\' OR LOWER(detail) LIKE ? ESCAPE '\\')",
        );
        for _ in 0..5 {
            args.push(Arg::Text(like_pattern(text)));
        }
    }
    if let Some(viewer) = &s.viewer {
        sql.push_str(" AND (kind <> 'account' OR actor = ? OR substr(actor, 1, length(?)) = ?)");
        args.push(Arg::Text(format!("user:{viewer}")));
        args.push(Arg::Text(format!("user:{viewer}/token:")));
        args.push(Arg::Text(format!("user:{viewer}/token:")));
    }
    (sql, args)
}

fn encode_tags(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".to_string())
}

macro_rules! perm_store_impl {
    ($name:ident, $row:ty, $conv:path) => {
        fn map_details(row: &$row) -> AgentDetails {
            use sqlx::Row;
            AgentDetails {
                instance_id: row.get("instance_id"),
                tenant_id: row.get("tenant_id"),
                display_name: row.get("display_name"),
                role: row.get("role"),
                catalog_id: row.get("catalog_id"),
                tags: serde_json::from_str(&row.get::<String, _>("tags")).unwrap_or_default(),
                runs_on: row.get("runs_on"),
                avatar: row.get("avatar"),
                updated_at: row.get("updated_at"),
            }
        }

        fn map_audit_row(row: &$row) -> AuditRecord {
            use sqlx::Row;
            AuditRecord {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                created_at: row.get("created_at"),
                last_at: row.get("last_at"),
                kind: row.get("kind"),
                action: row.get("action"),
                outcome: row.get("outcome"),
                actor: row.get("actor"),
                agent_did: row.get("agent_did"),
                key_id: row.get("key_id"),
                subject: row.get("subject"),
                detail: serde_json::from_str(&row.get::<String, _>("detail"))
                    .unwrap_or(serde_json::Value::Null),
                count: row.get("count"),
                dedupe_key: row.get("dedupe_key"),
                source: row
                    .get::<Option<String>, _>("source")
                    .unwrap_or_else(|| "system".to_string()),
                seq: row.get("seq"),
                prev_hash: row.get("prev_hash"),
                hash: row.get("hash"),
                delegation: row
                    .get::<Option<String>, _>("delegation")
                    .and_then(|d| serde_json::from_str(&d).ok()),
                commit: crate::console::store::Commitments {
                    actor_salt: row.try_get("actor_salt").ok().flatten(),
                    actor_digest: row.try_get("actor_digest").ok().flatten(),
                    subject_salt: row.try_get("subject_salt").ok().flatten(),
                    subject_digest: row.try_get("subject_digest").ok().flatten(),
                    delegation_salt: row.try_get("delegation_salt").ok().flatten(),
                    delegation_digest: row.try_get("delegation_digest").ok().flatten(),
                    redacted: row
                        .try_get::<Option<bool>, _>("redacted")
                        .ok()
                        .flatten()
                        .unwrap_or(false),
                },
            }
        }

        #[async_trait]
        impl PermStore for $name {
            async fn put_action_grant(&self, g: &ActionGrant) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.perm_action_grants
                         (tenant_id, subject, service, action, scope, expires_at, granted_by, granted_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id, subject, service, action) DO UPDATE
                         SET scope = excluded.scope, expires_at = excluded.expires_at,
                             granted_by = excluded.granted_by, granted_at = excluded.granted_at",
                ))
                .bind(&g.tenant_id)
                .bind(&g.subject)
                .bind(&g.service)
                .bind(&g.action)
                .bind(&g.scope)
                .bind(g.expires_at)
                .bind(&g.granted_by)
                .bind(g.granted_at)
                .execute(&self.pool)
                .await
                .context("auth.perm_action_grants upsert")?;
                Ok(())
            }

            async fn delete_action_grant(
                &self,
                tenant_id: &str,
                subject: &str,
                service: &str,
                action: &str,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.perm_action_grants
                     WHERE tenant_id = ? AND subject = ? AND service = ? AND action = ?",
                ))
                .bind(tenant_id)
                .bind(subject)
                .bind(service)
                .bind(action)
                .execute(&self.pool)
                .await
                .context("auth.perm_action_grants delete")?;
                Ok(res.rows_affected() > 0)
            }

            async fn list_action_grants(&self, tenant_id: &str) -> Result<Vec<ActionGrant>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.perm_action_grants WHERE tenant_id = ?
                     ORDER BY service, action, subject",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.perm_action_grants list")?;
                Ok(rows
                    .iter()
                    .map(|r| ActionGrant {
                        tenant_id: r.get("tenant_id"),
                        subject: r.get("subject"),
                        service: r.get("service"),
                        action: r.get("action"),
                        scope: r.get("scope"),
                        expires_at: r.get("expires_at"),
                        granted_by: r.get("granted_by"),
                        granted_at: r.get("granted_at"),
                    })
                    .collect())
            }

            async fn list_agent_details(&self, tenant_id: &str) -> Result<Vec<AgentDetails>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.perm_agent_details WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.perm_agent_details list")?;
                Ok(rows.iter().map(map_details).collect())
            }

            async fn put_agent_details(&self, d: &AgentDetails) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.perm_agent_details
                         (instance_id, tenant_id, display_name, role, catalog_id, tags,
                          runs_on, avatar, updated_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT (instance_id) DO UPDATE
                         SET display_name = excluded.display_name, role = excluded.role,
                             catalog_id = excluded.catalog_id, tags = excluded.tags,
                             runs_on = excluded.runs_on,
                             avatar = excluded.avatar,
                             updated_at = excluded.updated_at",
                ))
                .bind(&d.instance_id)
                .bind(&d.tenant_id)
                .bind(&d.display_name)
                .bind(&d.role)
                .bind(&d.catalog_id)
                .bind(encode_tags(&d.tags))
                .bind(&d.runs_on)
                .bind(&d.avatar)
                .bind(d.updated_at)
                .execute(&self.pool)
                .await
                .context("auth.perm_agent_details upsert")?;
                Ok(())
            }

            async fn set_agent_avatar(
                &self,
                tenant_id: &str,
                instance_id: &str,
                avatar: Option<&str>,
                updated_at: f64,
                not_after: f64,
            ) -> Result<bool> {
                let done = sqlx::query(&$conv(
                    "INSERT INTO auth.perm_agent_details
                         (instance_id, tenant_id, avatar, updated_at)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT (instance_id) DO UPDATE
                         SET avatar = excluded.avatar, updated_at = excluded.updated_at
                         WHERE perm_agent_details.updated_at <= ?",
                ))
                .bind(instance_id)
                .bind(tenant_id)
                .bind(avatar)
                .bind(updated_at)
                .bind(not_after)
                .execute(&self.pool)
                .await
                .context("auth.perm_agent_details avatar")?;
                Ok(done.rows_affected() > 0)
            }

            async fn list_reports_to(&self, tenant_id: &str) -> Result<Vec<(String, String)>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT subject, reports_to FROM auth.perm_reports_to WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.perm_reports_to list")?;
                Ok(rows.iter().map(|r| (r.get("subject"), r.get("reports_to"))).collect())
            }

            async fn set_reports_to(
                &self,
                tenant_id: &str,
                subject: &str,
                manager: Option<&str>,
            ) -> Result<()> {
                match manager {
                    Some(m) => sqlx::query(&$conv(
                        "INSERT INTO auth.perm_reports_to (tenant_id, subject, reports_to)
                         VALUES (?, ?, ?)
                         ON CONFLICT (tenant_id, subject) DO UPDATE SET reports_to = excluded.reports_to",
                    ))
                    .bind(tenant_id)
                    .bind(subject)
                    .bind(m)
                    .execute(&self.pool)
                    .await
                    .context("auth.perm_reports_to upsert")?,
                    None => sqlx::query(&$conv(
                        "DELETE FROM auth.perm_reports_to WHERE tenant_id = ? AND subject = ?",
                    ))
                    .bind(tenant_id)
                    .bind(subject)
                    .execute(&self.pool)
                    .await
                    .context("auth.perm_reports_to delete")?,
                };
                Ok(())
            }

            async fn reparent_reports(
                &self,
                tenant_id: &str,
                from: &str,
                to: Option<&str>,
            ) -> Result<()> {
                match to {
                    Some(t) => sqlx::query(&$conv(
                        "UPDATE auth.perm_reports_to SET reports_to = ?
                         WHERE tenant_id = ? AND reports_to = ? AND subject <> ?",
                    ))
                    .bind(t)
                    .bind(tenant_id)
                    .bind(from)
                    .bind(t)
                    .execute(&self.pool)
                    .await
                    .context("auth.perm_reports_to reparent")?,
                    None => sqlx::query(&$conv(
                        "DELETE FROM auth.perm_reports_to WHERE tenant_id = ? AND reports_to = ?",
                    ))
                    .bind(tenant_id)
                    .bind(from)
                    .execute(&self.pool)
                    .await
                    .context("auth.perm_reports_to orphan")?,
                };
                sqlx::query(&$conv(
                    "DELETE FROM auth.perm_reports_to WHERE tenant_id = ? AND (subject = ? OR reports_to = ?)",
                ))
                .bind(tenant_id)
                .bind(from)
                .bind(from)
                .execute(&self.pool)
                .await
                .context("auth.perm_reports_to drop")?;
                Ok(())
            }

            async fn put_staged(&self, c: &StagedChange) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.perm_staged_changes
                         (id, tenant_id, key, created_by, created_at, change)
                     VALUES (?, ?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id, key) DO UPDATE
                         SET created_by = excluded.created_by,
                             created_at = excluded.created_at,
                             change = excluded.change",
                ))
                .bind(&c.id)
                .bind(&c.tenant_id)
                .bind(&c.key)
                .bind(&c.created_by)
                .bind(c.created_at)
                .bind(c.change.to_string())
                .execute(&self.pool)
                .await
                .context("auth.perm_staged_changes upsert")?;
                Ok(())
            }

            async fn list_staged(&self, tenant_id: &str) -> Result<Vec<StagedChange>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.perm_staged_changes WHERE tenant_id = ?
                     ORDER BY created_at, id",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.perm_staged_changes list")?;
                Ok(rows
                    .iter()
                    .map(|r| StagedChange {
                        id: r.get("id"),
                        tenant_id: r.get("tenant_id"),
                        key: r.get("key"),
                        created_by: r.get("created_by"),
                        created_at: r.get("created_at"),
                        change: serde_json::from_str(&r.get::<String, _>("change"))
                            .unwrap_or(serde_json::Value::Null),
                    })
                    .collect())
            }

            async fn delete_staged(&self, tenant_id: &str, id: &str) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.perm_staged_changes WHERE tenant_id = ? AND id = ?",
                ))
                .bind(tenant_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .context("auth.perm_staged_changes delete")?;
                Ok(res.rows_affected() > 0)
            }

            async fn clear_staged(&self, tenant_id: &str) -> Result<u64> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.perm_staged_changes WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .execute(&self.pool)
                .await
                .context("auth.perm_staged_changes clear")?;
                Ok(res.rows_affected())
            }

            async fn search_audit(
                &self,
                tenant_id: &str,
                search: &AuditSearch,
                limit: i64,
                offset: i64,
            ) -> Result<(Vec<AuditRecord>, i64)> {
                use sqlx::Row;
                let (clause, args) = audit_where(tenant_id, search);
                let count_sql = $conv(&format!(
                    "SELECT CAST(COUNT(*) AS BIGINT) AS n FROM auth.tenant_audit WHERE {clause}"
                ));
                let mut count = sqlx::query(&count_sql);
                for a in &args {
                    count = match a {
                        Arg::Text(s) => count.bind(s.as_str()),
                        Arg::Num(f) => count.bind(*f),
                    };
                }
                let total: i64 = count
                    .fetch_one(&self.pool)
                    .await
                    .context("auth.tenant_audit search count")?
                    .try_get("n")?;
                let page_sql = $conv(&format!(
                    "SELECT * FROM auth.tenant_audit WHERE {clause}
                     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
                ));
                let mut page = sqlx::query(&page_sql);
                for a in &args {
                    page = match a {
                        Arg::Text(s) => page.bind(s.as_str()),
                        Arg::Num(f) => page.bind(*f),
                    };
                }
                let rows = page
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.tenant_audit search")?;
                Ok((rows.iter().map(map_audit_row).collect(), total))
            }

            async fn audit_action_counts(&self, tenant_id: &str) -> Result<Vec<(String, i64)>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT action, CAST(COUNT(*) AS BIGINT) AS n FROM auth.tenant_audit
                     WHERE tenant_id = ? AND kind <> 'account' GROUP BY action ORDER BY action",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_audit action counts")?;
                Ok(rows
                    .iter()
                    .map(|r| (r.get("action"), r.get("n")))
                    .collect())
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;
    use crate::console::sql::PostgresConsoleStore;

    fn numbered(sql: &str) -> String {
        crate::store::numbered(sql)
    }

    perm_store_impl!(PostgresConsoleStore, sqlx::postgres::PgRow, numbered);
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;
    use crate::console::sql::SqliteConsoleStore;

    fn verbatim(sql: &str) -> String {
        sql.to_string()
    }

    perm_store_impl!(SqliteConsoleStore, sqlx::sqlite::SqliteRow, verbatim);
}
