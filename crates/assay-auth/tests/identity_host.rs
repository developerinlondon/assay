use assay_auth::admin_audit::tuple_tenants;
use assay_auth::console::orgs::org_did;
use assay_auth::principal::parse_did;
use assay_auth::store::{User, configure_did_host};

#[test]
fn application_selects_the_authority_before_issuing_identities() {
    assert!(assay_auth::store::try_did_host().is_err());
    for invalid in [
        "",
        "https://id.test",
        "a..b",
        "-id.test",
        "id.test/",
        "id.test:42",
        "a'b",
    ] {
        assert!(configure_did_host(invalid, None).is_err());
    }
    assert!(configure_did_host("id.example.test", Some("id.example.test")).is_err());
    configure_did_host("id.example.test", None).unwrap();
    configure_did_host("id.example.test", None).unwrap();
    assert!(configure_did_host("other.example.test", None).is_err());
    let owner = User {
        id: "usr_owner".into(),
        display_name: None,
        email: None,
        email_verified: false,
        created_at: 0.0,
        did_slug: Some("owner".into()),
    };
    assert_eq!(owner.did(), "did:web:id.example.test:usr_owner:owner");
    assert_eq!(org_did("org_a"), "did:web:id.example.test:org_a");
    let agent = "did:web:id.example.test:org_a:worker";
    assert_eq!(parse_did(agent), Some(("org_a", "worker")));
    assert_eq!(parse_did("did:web:other.example.test:org_a:worker"), None);
    assert_eq!(
        tuple_tenants("agent", agent, "user", "usr_owner"),
        ["org_a", "usr_owner"]
    );
}
