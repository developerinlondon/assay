//! The only writer of `auth.tenant_members` rows. Each write updates the
//! member's revocable `role:<role>` grant in the same transaction, and only
//! when the role changes, so a revoked default grant stays revoked.

pub(crate) const MEMBER_ROLE: &str =
    "SELECT role FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?";
pub(crate) const UPSERT_MEMBER: &str =
    "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
     VALUES (?, ?, ?, ?, ?)
     ON CONFLICT (tenant_id, user_id) DO UPDATE
         SET role = excluded.role, updated_at = excluded.updated_at";
pub(crate) const DELETE_MEMBER: &str =
    "DELETE FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?";
pub(crate) const DROP_GRANT: &str =
    "DELETE FROM auth.authz_grants WHERE principal = ? AND org = ? AND source = 'membership'";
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
            sqlx::query(&$conv(m::DROP_GRANT))
                .bind(user)
                .bind(tenant)
                .execute(&mut *$conn)
                .await
                .context("auth.authz_grants drop membership")?;
            if let Some(role) = new.filter(|r| *r != "none") {
                sqlx::query(&$conv(m::ADD_GRANT))
                    .bind(user)
                    .bind(tenant)
                    .bind($crate::authz::scope_of(tenant, None))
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
    /// Writes that set who is a member, and so must move the grant with them.
    fn writes_members(line: &str) -> bool {
        [
            "INSERT INTO auth.tenant_members",
            "DELETE FROM auth.tenant_members",
        ]
        .iter()
        .any(|w| line.contains(w))
            || line.contains("UPDATE auth.tenant_members SET role")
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
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let allowed = ["authz/membership.rs", "console/orgs/schema.rs"];
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let offenders: Vec<String> = files
            .iter()
            .filter(|p| !allowed.iter().any(|a| p.ends_with(a)))
            .flat_map(|p| {
                let text = std::fs::read_to_string(p).unwrap();
                text.lines()
                    .enumerate()
                    .filter(|(_, l)| writes_members(l))
                    .map(|(n, _)| format!("{}:{}", p.display(), n + 1))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(files.len() > 50, "walked {} files", files.len());
        assert!(
            offenders.is_empty(),
            "member rows written outside authz::membership: {offenders:?}"
        );
    }
}
