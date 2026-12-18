//! Expiring grants: an expired tuple does not exist for `check`, at the
//! seed, in a userset hop or on an arrow edge, before any sweeper runs.

use super::*;
use assay_auth::zanzibar::TupleFilter;

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

async fn circle_schema(store: &dyn ZanzibarStore) {
    store
        .define_namespace(&NamespaceSchema::new("user"))
        .await
        .unwrap();
    store
        .define_namespace(&NamespaceSchema::new("family").with_relation(
            "member",
            RelationDef::relation("member", vec![TypeRef::direct("user")]),
        ))
        .await
        .unwrap();
    store
        .define_namespace(
            &NamespaceSchema::new("circle")
                .with_relation(
                    "viewer",
                    RelationDef::relation("viewer", vec![TypeRef::userset("family", "member")]),
                )
                .with_relation(
                    "view",
                    RelationDef::permission("view", PermissionExpr::direct("viewer")),
                ),
        )
        .await
        .unwrap();
}

fn member() -> Tuple {
    Tuple::direct(
        ObjectRef::new("family", "f"),
        "member",
        SubjectRef::direct("user", "alice"),
    )
}

fn viewer() -> Tuple {
    Tuple::direct(
        ObjectRef::new("circle", "c"),
        "viewer",
        SubjectRef::userset("family", "f", "member"),
    )
}

async fn alice_views(store: &dyn ZanzibarStore) -> CheckResult {
    store
        .check(
            &ObjectRef::new("circle", "c"),
            "view",
            &SubjectRef::direct("user", "alice"),
            Consistency::Minimum,
        )
        .await
        .unwrap()
}

pub async fn expiry_applies_at_the_seed_and_in_the_userset_hop(store: &dyn ZanzibarStore) {
    circle_schema(store).await;
    assert_eq!(
        store
            .set_grant(&member(), Some(now() + 600.0))
            .await
            .unwrap(),
        None
    );
    assert_eq!(store.set_grant(&viewer(), None).await.unwrap(), None);
    let CheckResult::Allowed { resolved_via } = alice_views(store).await else {
        panic!("live grants allow");
    };
    assert_eq!(
        resolved_via,
        vec![viewer(), member()],
        "both hops are named"
    );

    let previous = store.set_grant(&member(), Some(now() - 1.0)).await.unwrap();
    assert!(
        matches!(previous, Some(Some(_))),
        "shortening reports the old expiry"
    );
    assert_eq!(alice_views(store).await, CheckResult::Denied, "expired hop");

    store.set_grant(&member(), None).await.unwrap();
    store.set_grant(&viewer(), Some(now() - 1.0)).await.unwrap();
    assert_eq!(
        alice_views(store).await,
        CheckResult::Denied,
        "expired seed"
    );

    store
        .set_grant(&viewer(), Some(now() + 600.0))
        .await
        .unwrap();
    store.write_tuples(&[viewer()]).await.unwrap();
    store.write_tuple(&viewer()).await.unwrap();
    let grants = store.list_grants(&TupleFilter::default()).await.unwrap();
    assert!(
        grants.iter().any(|(t, e)| t == &viewer() && e.is_some()),
        "writing a live grant again leaves its expiry"
    );
    for write in [true, false] {
        store.set_grant(&viewer(), Some(now() - 1.0)).await.unwrap();
        if write {
            store.write_tuple(&viewer()).await.unwrap();
        } else {
            store.write_tuples(&[viewer()]).await.unwrap();
        }
        assert!(
            matches!(alice_views(store).await, CheckResult::Allowed { .. }),
            "writing an expired, unswept tuple grants it, as it would once swept"
        );
    }
    store.set_grant(&viewer(), Some(now() - 1.0)).await.unwrap();

    let listed = store.list_tuples(&TupleFilter::default()).await.unwrap();
    assert!(
        !listed.contains(&viewer()),
        "list_tuples hides expired tuples"
    );
    let grants = store.list_grants(&TupleFilter::default()).await.unwrap();
    assert!(grants.iter().any(|(t, e)| t == &viewer() && e.is_some()));
    assert_eq!(
        store.delete_expired(now(), 100).await.unwrap(),
        vec![viewer()]
    );
    assert!(
        store
            .list_grants(&TupleFilter::default())
            .await
            .unwrap()
            .iter()
            .all(|(t, _)| t != &viewer())
    );
}

pub async fn expiry_applies_on_an_arrow_edge(store: &dyn ZanzibarStore) {
    store
        .define_namespace(&NamespaceSchema::new("user"))
        .await
        .unwrap();
    store
        .define_namespace(
            &NamespaceSchema::new("node")
                .with_relation(
                    "account",
                    RelationDef::relation("account", vec![TypeRef::direct("user")]),
                )
                .with_relation(
                    "parent",
                    RelationDef::relation("parent", vec![TypeRef::direct("node")]),
                )
                .with_relation(
                    "up",
                    RelationDef::permission(
                        "up",
                        PermissionExpr::union(
                            PermissionExpr::direct("account"),
                            PermissionExpr::arrow("parent", "up"),
                        ),
                    ),
                ),
        )
        .await
        .unwrap();
    store
        .write_tuple(&Tuple::direct(
            ObjectRef::new("node", "a"),
            "account",
            SubjectRef::direct("user", "ua"),
        ))
        .await
        .unwrap();
    let edge = Tuple::direct(
        ObjectRef::new("node", "b"),
        "parent",
        SubjectRef::direct("node", "a"),
    );
    store.set_grant(&edge, Some(now() + 600.0)).await.unwrap();
    let up = || async {
        store
            .check(
                &ObjectRef::new("node", "b"),
                "up",
                &SubjectRef::direct("user", "ua"),
                Consistency::Minimum,
            )
            .await
            .unwrap()
    };
    let CheckResult::Allowed { resolved_via } = up().await else {
        panic!("live arrow allows");
    };
    assert_eq!(resolved_via[0], edge, "the arrow edge leads the trace");
    store.set_grant(&edge, Some(now() - 1.0)).await.unwrap();
    assert_eq!(up().await, CheckResult::Denied, "expired arrow edge");
}

#[tokio::test]
async fn sqlite_expiry_at_seed_and_hop() {
    expiry_applies_at_the_seed_and_in_the_userset_hop(&super::sqlite_tests::setup_sqlite().await)
        .await;
}

#[tokio::test]
async fn sqlite_expiry_on_arrow() {
    expiry_applies_on_an_arrow_edge(&super::sqlite_tests::setup_sqlite().await).await;
}
