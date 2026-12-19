//! The only writer of `auth.tenant_members` rows. A role change replaces the
//! member's Org-wide `role:*` grants with the new role's, and leaving drops
//! every grant it held in the Org, in the same transaction. An unchanged role
//! touches no grant, so a revoked default grant stays revoked.

pub(crate) const MEMBER_ROLE: &str =
    "SELECT role FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?";
pub(crate) const UPSERT_MEMBER: &str =
    "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
     VALUES (?, ?, ?, ?, ?)
     ON CONFLICT (tenant_id, user_id) DO UPDATE
         SET role = excluded.role, updated_at = excluded.updated_at";
pub(crate) const DELETE_MEMBER: &str =
    "DELETE FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?";
/// Leaving takes every grant the principal held in the Org, whatever its source.
pub(crate) const DROP_ALL: &str = "DELETE FROM auth.authz_grants WHERE principal = ? AND org = ?";
/// A new role replaces every Org-wide role grant, whatever its source.
pub(crate) const DROP_ROLES: &str = "DELETE FROM auth.authz_grants
     WHERE principal = ? AND org = ? AND scope = ? AND policy LIKE 'role:%'";
pub(crate) const ADD_GRANT: &str =
    "INSERT INTO auth.authz_grants (principal, org, scope, policy, source, granted_by, granted_at)
     VALUES (?, ?, ?, ?, 'membership', NULL, ?)
     ON CONFLICT (principal, scope, policy) DO NOTHING";
/// A purged account's memberships and every grant it held; each binds the user id.
pub(crate) const PURGE: [&str; 2] = [
    "DELETE FROM auth.authz_grants WHERE principal = ?",
    "DELETE FROM auth.tenant_members WHERE user_id = ?",
];

/// The member's role in the tenant, read on `$conn`.
macro_rules! member_role {
    ($conn:expr, $conv:tt, $tenant:expr, $user:expr) => {{
        use sqlx::Row;
        sqlx::query(&$conv($crate::authz::membership::MEMBER_ROLE))
            .bind($tenant)
            .bind($user)
            .fetch_optional(&mut *$conn)
            .await
            .context("auth.tenant_members role")?
            .map(|r| r.get::<String, _>("role"))
    }};
}

/// Moves a member from role `$old` to `$new` (`None` is no row) on `$conn`,
/// which the caller holds inside its transaction.
macro_rules! write_membership {
    ($conn:expr, $conv:tt, $tenant:expr, $user:expr, $old:expr, $new:expr, $now:expr) => {{
        use $crate::authz::membership as m;
        let (old, new): (Option<&str>, Option<&str>) = ($old, $new);
        let (tenant, user, now): (&str, &str, f64) = ($tenant, $user, $now);
        let upsert = $conv(m::UPSERT_MEMBER);
        let delete = $conv(m::DELETE_MEMBER);
        let q = match new {
            Some(role) => sqlx::query(&upsert)
                .bind(tenant)
                .bind(user)
                .bind(role)
                .bind(now)
                .bind(now),
            None => sqlx::query(&delete).bind(tenant).bind(user),
        };
        q.execute(&mut *$conn)
            .await
            .context("auth.tenant_members write")?;
        if old != new {
            let scope = $crate::authz::scope_of(tenant, None);
            let role = new.filter(|r| *r != "none");
            let drop = $conv(if role.is_some() {
                m::DROP_ROLES
            } else {
                m::DROP_ALL
            });
            let mut q = sqlx::query(&drop).bind(user).bind(tenant);
            if role.is_some() {
                q = q.bind(&scope);
            }
            q.execute(&mut *$conn)
                .await
                .context("auth.authz_grants drop membership")?;
            if let Some(role) = role {
                sqlx::query(&$conv(m::ADD_GRANT))
                    .bind(user)
                    .bind(tenant)
                    .bind(&scope)
                    .bind(format!("role:{role}"))
                    .bind(now)
                    .execute(&mut *$conn)
                    .await
                    .context("auth.authz_grants add membership")?;
            }
        }
    }};
}

pub(crate) use {member_role, write_membership};

#[cfg(test)]
mod tests {
    const WRITES: [&str; 6] = [
        "insert into ",
        "insert or replace into ",
        "insert or ignore into ",
        "replace into ",
        "delete from ",
        "update ",
    ];

    fn is_word(c: Option<char>) -> bool {
        c.is_some_and(|c| c.is_alphanumeric() || c == '_')
    }

    /// Whether `stmt` writes a `tenant_members` row's membership: any insert
    /// or delete, or an update whose `SET` touches the role or the keys.
    fn writes_members(stmt: &str) -> bool {
        WRITES.iter().any(|verb| {
            stmt.match_indices(verb).any(|(at, _)| {
                let rest = &stmt[at + verb.len()..];
                let rest = rest.strip_prefix("auth.").unwrap_or(rest);
                let Some(after) = rest.strip_prefix("tenant_members") else {
                    return false;
                };
                let set = after.split(" where ").next().unwrap_or("");
                !is_word(stmt[..at].chars().last())
                    && !is_word(after.chars().next())
                    && (*verb != "update "
                        || set
                            .split(|c: char| !is_word(Some(c)))
                            .any(|w| ["role", "user_id", "tenant_id"].contains(&w)))
            })
        })
    }

    /// Member writes in `text`, lowercased with whitespace collapsed so a
    /// statement split across lines still reads as one.
    fn member_writes(text: &str) -> Vec<String> {
        let flat = text
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        flat.split(';')
            .filter(|stmt| writes_members(stmt))
            .map(|stmt| stmt.trim().chars().take(120).collect())
            .collect()
    }

    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn only_this_module_writes_member_rows() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        for krate in std::fs::read_dir(&crates).unwrap() {
            let src = krate.unwrap().path().join("src");
            if src.is_dir() {
                rust_files(&src, &mut files);
            }
        }
        let allowed = [
            "assay-auth/src/authz/membership.rs",
            "assay-auth/src/console/orgs/schema.rs",
        ];
        let offenders: Vec<String> = files
            .iter()
            .filter(|p| !allowed.iter().any(|a| p.ends_with(a)))
            .flat_map(|p| {
                let text = std::fs::read_to_string(p).unwrap();
                member_writes(&text)
                    .into_iter()
                    .map(move |w| format!("{}: {w}", p.display()))
            })
            .collect();
        assert!(files.len() > 200, "walked {} files", files.len());
        assert!(
            offenders.is_empty(),
            "member rows written outside authz::membership: {offenders:#?}"
        );
    }
}
