//! A VM with an environment allow list gives no module the host's credentials.

use std::time::Duration;

use assay::lua::{VmOptions, create_isolated_vm};

/// A VM that sees only `allow` of the environment.
fn isolated(allow: &[&str]) -> mlua::Lua {
    let client = assay::lua::builtins::http::client_builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    create_isolated_vm(
        client,
        VmOptions::default(),
        None,
        allow.iter().map(|k| k.to_string()).collect(),
    )
    .unwrap()
}

async fn eval(vm: &mlua::Lua, script: &str) -> mlua::Result<()> {
    vm.load(script).exec_async().await
}

/// Set once for the whole test binary; no test relies on these being absent.
fn host_secrets() {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| {
        for name in [
            "GITHUB_TOKEN",
            "CLICKUP_TOKEN",
            "PLANE_API_KEY",
            "DD_API_KEY",
            "N8N_API_KEY",
            "HULY_TOKEN",
            "EXCALIDASH_TOKEN",
            "ASSAY_ADMIN_KEY",
            "OPENCLAW_TOKEN",
            "TYPESAFE_API_KEY",
            "CLAYINBOX_API_KEY",
            "TS_CLIENT_ID",
            "TS_CLIENT_SECRET",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "ASSAY_ISOLATION_LISTED",
        ] {
            // Safe here: set before any VM of this module reads the environment.
            unsafe { std::env::set_var(name, "host-secret") };
        }
    });
}

#[tokio::test]
async fn the_environment_shows_only_listed_names() {
    host_secrets();
    let script = r#"
        assert.eq(env.isolated, true)
        assert.eq(env.get("GITHUB_TOKEN"), nil)
        assert.eq(require("os").getenv("GITHUB_TOKEN"), nil)
        assert.eq(env.get("ASSAY_ISOLATION_LISTED"), "host-secret")
        local names = env.list()
        assert.eq(#names, 1)
    "#;
    eval(&isolated(&["ASSAY_ISOLATION_LISTED"]), script)
        .await
        .unwrap();
    eval(&isolated(&[]), "assert.eq(#env.list(), 0)")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_client_without_a_key_is_refused() {
    host_secrets();
    let url = "http://127.0.0.1:1";
    let calls = [
        r#"require("assay.github").client({})"#.to_string(),
        r#"require("assay.github").latest_release("o", "r")"#.to_string(),
        r#"require("assay.clickup").client({})"#.to_string(),
        r#"require("assay.plane").client({})"#.to_string(),
        r#"require("assay.datadog").client({})"#.to_string(),
        format!(r#"require("assay.n8n").client("{url}")"#),
        r#"require("assay.huly").client({})"#.to_string(),
        format!(r#"require("assay.excalidash").client({{ base_url = "{url}" }})"#),
        format!(r#"require("assay.openclaw").client("{url}")"#),
        format!(r#"require("assay.engine.core").client({{ engine_url = "{url}" }})"#),
        format!(r#"require("assay.engine.auth").client({{ engine_url = "{url}" }})"#),
        format!(r#"require("assay.engine.workflow").client({{ engine_url = "{url}" }})"#),
        format!(r#"require("assay.engine.vault").client({{ engine_url = "{url}" }})"#),
        r#"require("assay.jev").client({})"#.to_string(),
        r#"require("assay.clayinbox").client({})"#.to_string(),
        r#"require("assay.tailscale").client({})"#.to_string(),
        r#"require("assay.uploadpost").client({})"#.to_string(),
    ];
    for call in calls {
        let result = eval(&isolated(&[]), &call).await;
        assert!(result.is_err(), "{call} built without a key");
    }
}

#[tokio::test]
async fn a_client_given_its_key_still_builds() {
    let script = r#"
        require("assay.github").client({ token = "k" })
        require("assay.clickup").client({ token = "k" })
        require("assay.datadog").client({ api_key = "k" })
        require("assay.aws.ec2").client({ access_key = "k", secret_key = "s", region = "r" })
    "#;
    eval(&isolated(&[]), script).await.unwrap();
}

#[tokio::test]
async fn aws_reads_no_host_file_and_no_listed_name_opens_one() {
    host_secrets();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("credentials");
    std::fs::write(
        &file,
        "[default]\naws_access_key_id = host-id\naws_secret_access_key = host-secret\n",
    )
    .unwrap();
    let path = file.display();
    let calls = [
        format!(
            r#"require("assay.aws.sts").credentials({{ profile = "default",
                credentials_file = "{path}", config_file = "{path}" }})"#
        ),
        format!(
            r#"require("assay.aws.s3").client({{ region = "r", profile = "default",
                credentials_file = "{path}" }})"#
        ),
        r#"require("assay.aws.sts").credentials()"#.to_string(),
    ];
    for call in calls {
        let err = eval(&isolated(&[]), &call).await.unwrap_err().to_string();
        assert!(err.contains("host credentials are off"), "{call}: {err}");
    }
}

#[tokio::test]
async fn aws_uses_keys_from_listed_names_only() {
    host_secrets();
    let call = r#"assert.eq(require("assay.aws.sts").credentials().access_key, "host-secret")"#;
    eval(
        &isolated(&["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"]),
        call,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn cluster_and_key_file_sources_are_refused() {
    let calls = [
        r#"require("assay.k8s").resources:list("ns", "pod", { base_url = "http://127.0.0.1:1" })"#,
        r#"require("assay.k8s").resources:list("ns", "pod", { context = "c" })"#,
        r#"require("assay.oauth2").from_file("/nonexistent/a", "/nonexistent/b")"#,
        r#"require("assay.zitadel").client({ url = "http://127.0.0.1:1", domain = "d",
            machine_key_file = "/nonexistent/k" })"#,
    ];
    for call in calls {
        let err = eval(&isolated(&[]), call).await.unwrap_err().to_string();
        assert!(err.contains("host credentials are off"), "{call}: {err}");
    }
}

#[tokio::test]
async fn the_isolation_flag_cannot_be_assigned() {
    let script = r#"
        assert.eq(pcall(function() env.isolated = false end), false)
        assert.eq(pcall(setmetatable, env, {}), false)
        assert.eq(env.isolated, true)
    "#;
    eval(&isolated(&[]), script).await.unwrap();
}

#[tokio::test]
async fn an_isolated_vm_cannot_change_the_process_environment() {
    let script = r#"assert.eq(pcall(env.set, "ASSAY_ISOLATION_WRITTEN", "x"), false)"#;
    eval(&isolated(&[]), script).await.unwrap();
    assert!(std::env::var("ASSAY_ISOLATION_WRITTEN").is_err());
}

#[tokio::test]
async fn neutronid_takes_no_address_from_an_unlisted_name() {
    let server = crate::answering(serde_json::json!([])).await;
    // No other test of this binary reads this name.
    unsafe { std::env::set_var("ASSAY_ENGINE_URL", server.uri()) };
    let script = r#"pcall(function() neutronid.client():list_blueprints() end)"#;
    eval(&isolated(&[]), script).await.unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
}
