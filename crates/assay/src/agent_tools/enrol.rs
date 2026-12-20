//! `assay agent enrol`: enrol a desktop agent (Claude Desktop, Codex app, ...)
//! with NeutronID. The private key is generated on, and never leaves, the
//! desktop. `keygen` writes a pending key file and prints the public key for
//! the tenant owner to register; `finish` checks the published DID document,
//! signs the agent card and proves a token exchange; `token` prints a fresh
//! machine token.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::apply::expand_home;
use crate::neutronid::{NeutronIdClient, keygen, public_key_of};

pub struct Env {
    pub engine_url: String,
    pub publisher_url: String,
    pub key_dir: PathBuf,
}

impl Env {
    fn client(&self) -> NeutronIdClient {
        NeutronIdClient::new(self.engine_url.clone()).with_publisher_url(self.publisher_url.clone())
    }

    fn pending(&self, name: &str) -> Result<PathBuf, String> {
        let plain = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        plain
            .then(|| {
                self.key_dir
                    .join(format!("pending-{}.json", name.to_lowercase()))
            })
            .ok_or_else(|| "--name may use letters, digits, - and _ only".to_string())
    }

    fn key_for(&self, did: &str) -> Result<PathBuf, String> {
        let (_, slug) = parse_did(did)?;
        let plain = !slug.is_empty()
            && slug
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        plain
            .then(|| self.key_dir.join(format!("{slug}.json")))
            .ok_or_else(|| format!("unexpected characters in the DID's slug: {slug}"))
    }
}

pub fn default_key_dir() -> PathBuf {
    expand_home("~/.config/neutronid/keys")
}

fn write_private(path: &Path, doc: &Value) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let text = serde_json::to_string_pretty(doc).map_err(|e| e.to_string())?;
    writeln!(file, "{text}").map_err(|e| e.to_string())
}

fn load(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn run_keygen(env: &Env, name: &str) -> Result<Value, String> {
    let path = env.pending(name)?;
    if path.exists() {
        return Err(format!(
            "{} exists; finish or remove it first",
            path.display()
        ));
    }
    let pair = keygen();
    write_private(
        &path,
        &json!({"private_key": pair.private_key, "public_key": pair.public_key, "display_name": name}),
    )?;
    Ok(json!({"name": name, "public_key": pair.public_key, "key_file": path}))
}

/// The tenant and slug of `did:web:neutronid.ai:<tenant>:<slug>`.
fn parse_did(did: &str) -> Result<(String, String), String> {
    match did.split(':').collect::<Vec<_>>().as_slice() {
        ["did", "web", "neutronid.ai", tenant, slug] => Ok((tenant.to_string(), slug.to_string())),
        _ => Err("expected did:web:neutronid.ai:<tenant>:<slug>".into()),
    }
}

/// True when the published DID document names `did` and carries `public_key`.
fn document_carries(doc: &Value, did: &str, public_key: &str) -> bool {
    let methods = ["verificationMethod", "assertionMethod"]
        .iter()
        .flat_map(|k| doc[k].as_array().into_iter().flatten());
    doc["id"] == did
        && methods
            .into_iter()
            .any(|m| m["publicKeyJwk"]["x"] == public_key)
}

pub async fn run_finish(env: &Env, name: &str, did: &str) -> Result<Value, String> {
    let src = env.pending(name)?;
    let key = load(&src)?;
    let (private, public) = (
        key["private_key"]
            .as_str()
            .ok_or("pending key has no private_key")?,
        key["public_key"]
            .as_str()
            .ok_or("pending key has no public_key")?,
    );
    if public_key_of(private)? != public {
        return Err("pending key file is corrupt: public key does not match the seed".into());
    }
    let (tenant, slug) = parse_did(did)?;
    let client = env.client();
    let doc = client
        .fetch_did(&tenant, &slug)
        .await
        .map_err(|e| format!("DID document not published yet: {e}"))?;
    let doc: Value = serde_json::from_str(&doc).map_err(|e| format!("DID document: {e}"))?;
    if !document_carries(&doc, did, public) {
        return Err("published DID document does not carry this machine's public key".into());
    }
    // The card is signed as the engine serves it, not as the publisher caches it.
    NeutronIdClient::new(env.engine_url.clone())
        .with_publisher_url(env.engine_url.clone())
        .sign_card(did, private, &tenant, &slug)
        .await
        .map_err(|e| format!("card signature refused: {e}"))?;
    let token = client.exchange_token(did, private).await?;
    let mut final_key = key.clone();
    for (k, v) in [
        ("did", did),
        ("tenant_id", &tenant),
        ("slug", &slug),
        ("engine", &env.engine_url),
    ] {
        final_key[k] = json!(v);
    }
    let dest = env.key_for(did)?;
    write_private(&dest, &final_key)?;
    std::fs::remove_file(&src).map_err(|e| format!("{}: {e}", src.display()))?;
    Ok(json!({"did": did, "key_file": dest, "card_signed": true,
              "token_type": token["token_type"], "expires_in": token["expires_in"]}))
}

pub async fn run_token(env: &Env, did: &str) -> Result<String, String> {
    let key = load(&env.key_for(did)?)?;
    let private = key["private_key"]
        .as_str()
        .ok_or("key file has no private_key")?;
    let token = env.client().exchange_token(did, private).await?;
    token["access_token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "no access_token".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(dir: &Path) -> Env {
        Env {
            engine_url: "https://e".into(),
            publisher_url: "https://p".into(),
            key_dir: dir.to_path_buf(),
        }
    }

    #[test]
    fn keygen_writes_a_private_pending_file_once() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("assay-enrol-{}", std::process::id()));
        let out = run_keygen(&env(&dir), "Wolverine").unwrap();
        let file = dir.join("pending-wolverine.json");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(load(&file).unwrap()["public_key"], out["public_key"]);
        assert!(run_keygen(&env(&dir), "wolverine").is_err());
        assert!(run_keygen(&env(&dir), "../x").is_err());
        let e = env(&dir);
        assert!(e.key_for("did:web:neutronid.ai:t:../x").is_err());
        assert!(e.key_for("did:web:neutronid.ai:t:s1").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn did_and_document_checks() {
        assert!(parse_did("did:web:neutronid.ai:t:s").is_ok());
        assert!(parse_did("did:web:other.test:t:s").is_err());
        let doc = json!({"id": "d", "verificationMethod": [{"publicKeyJwk": {"x": "KEY"}}]});
        assert!(document_carries(&doc, "d", "KEY"));
        assert!(!document_carries(&doc, "d", "OTHER"));
        assert!(!document_carries(&doc, "x", "KEY"));
    }

    #[tokio::test]
    async fn finish_refuses_a_pending_key_whose_public_half_does_not_match() {
        let dir = std::env::temp_dir().join(format!("assay-enrol-bad-{}", std::process::id()));
        let e = env(&dir);
        run_keygen(&e, "bad").unwrap();
        let file = dir.join("pending-bad.json");
        let mut key = load(&file).unwrap();
        key["public_key"] = json!("AAAA");
        std::fs::write(&file, key.to_string()).unwrap();
        let err = run_finish(&e, "bad", "did:web:neutronid.ai:t:s")
            .await
            .unwrap_err();
        assert!(err.contains("does not match the seed"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
