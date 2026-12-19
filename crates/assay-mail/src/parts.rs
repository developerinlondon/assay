//! Message content as A2A v1.0 parts: exactly one of `text`, `raw`, `url`
//! or `data`, with optional `mediaType`, `filename` and `metadata`.

use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::types::MailLimits;

/// Metadata keys under this prefix are written by the server only.
pub const RESERVED_PREFIX: &str = "neutronid.ai/";

/// Path segment that marks a URL as a NeutronID blob reference.
pub const BLOB_PATH: &str = "/api/v1/engine/messages/blobs/";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub kind: String,
    pub text: Option<String>,
    pub data: Option<Value>,
    #[serde(skip)]
    pub raw: Option<Vec<u8>>,
    pub url: Option<String>,
    pub blob_id: Option<String>,
    pub media_type: Option<String>,
    pub filename: Option<String>,
    pub size_bytes: i64,
    pub sha256: Option<String>,
    pub metadata: Value,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PartError {
    Invalid(String),
    TooLarge(String),
}

impl Part {
    pub fn text(text: &str, media_type: &str) -> Self {
        Self {
            kind: "text".to_string(),
            text: Some(text.to_string()),
            data: None,
            raw: None,
            url: None,
            blob_id: None,
            media_type: Some(media_type.to_string()),
            filename: None,
            size_bytes: text.len() as i64,
            sha256: None,
            metadata: json!({}),
        }
    }

    /// Bytes this part contributes to the message size limit. Blob
    /// references are stored once in `mail.blobs` and do not count.
    pub fn inline_bytes(&self) -> usize {
        let content = match self.kind.as_str() {
            "text" => self.text.as_ref().map_or(0, String::len),
            "raw" => self.raw.as_ref().map_or(0, Vec::len),
            "data" => self.data.as_ref().map_or(0, |d| d.to_string().len()),
            _ => self.url.as_ref().map_or(0, String::len),
        };
        let metadata = if self.metadata.as_object().is_some_and(|m| m.is_empty()) {
            0
        } else {
            self.metadata.to_string().len()
        };
        content
            + metadata
            + self.filename.as_ref().map_or(0, String::len)
            + self.media_type.as_ref().map_or(0, String::len)
    }

    pub fn is_file(&self) -> bool {
        self.kind == "raw" || self.blob_id.is_some() || self.filename.is_some()
    }

    /// A2A v1.0 JSON, with the server's `neutronid.ai/*` metadata added.
    pub fn to_a2a(&self) -> Value {
        self.render(true)
    }

    /// As [`Part::to_a2a`], but a raw part's bytes are left out and marked
    /// `neutronid.ai/omitted`, for listings that must stay small.
    pub fn to_a2a_without_raw(&self) -> Value {
        self.render(false)
    }

    fn render(&self, inline_raw: bool) -> Value {
        let mut out = Map::new();
        match self.kind.as_str() {
            "text" => {
                out.insert("text".into(), json!(self.text.clone().unwrap_or_default()));
            }
            "data" => {
                out.insert("data".into(), self.data.clone().unwrap_or(Value::Null));
            }
            "url" => {
                out.insert("url".into(), json!(self.url.clone().unwrap_or_default()));
            }
            _ if inline_raw => {
                let raw = self.raw.as_deref().unwrap_or_default();
                out.insert("raw".into(), json!(BASE64.encode(raw)));
            }
            _ => {
                out.insert("raw".into(), json!(""));
            }
        }
        if let Some(m) = &self.media_type {
            out.insert("mediaType".into(), json!(m));
        }
        if let Some(f) = &self.filename {
            out.insert("filename".into(), json!(f));
        }
        let mut metadata = self.metadata.as_object().cloned().unwrap_or_default();
        if let Some(blob) = &self.blob_id {
            metadata.insert(format!("{RESERVED_PREFIX}blobId"), json!(blob));
        }
        if self.kind == "raw" && !inline_raw {
            metadata.insert(format!("{RESERVED_PREFIX}omitted"), json!(true));
        }
        if let Some(sha) = &self.sha256 {
            metadata.insert(format!("{RESERVED_PREFIX}sha256"), json!(sha));
        }
        if self.kind == "raw" || self.blob_id.is_some() {
            metadata.insert(format!("{RESERVED_PREFIX}size"), json!(self.size_bytes));
        }
        if self.kind == "url" && self.blob_id.is_none() {
            metadata.insert(format!("{RESERVED_PREFIX}trust"), json!("external_link"));
        }
        if !metadata.is_empty() {
            out.insert("metadata".into(), Value::Object(metadata));
        }
        Value::Object(out)
    }
}

pub fn strip_reserved(metadata: Option<&Value>) -> Value {
    let mut clean = Map::new();
    if let Some(Value::Object(m)) = metadata {
        for (k, v) in m {
            if !k.starts_with(RESERVED_PREFIX) {
                clean.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(clean)
}

fn str_field(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, PartError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(PartError::Invalid(format!("part {key} must be a string"))),
    }
}

/// The blob id when `url` points at a NeutronID blob.
/// The blob id when `url` is exactly `<origin>/api/v1/engine/messages/blobs/<ulid>`
/// for one of the configured public origins (exact scheme, host and port).
/// A look-alike path on any other origin is an ordinary external link, so a
/// client never sends its NeutronID credential there.
pub fn blob_ref(url: &str, origins: &[String]) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let ours = origins
        .iter()
        .filter_map(|o| url::Url::parse(o).ok())
        .any(|o| o.origin() == parsed.origin());
    if !ours
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
    {
        return None;
    }
    let id = parsed.path().strip_prefix(BLOB_PATH)?;
    crate::ids::is_ulid(id).then(|| id.to_string())
}

/// One A2A part from client JSON. Reserved metadata is dropped.
pub fn parse_a2a(
    value: &Value,
    limits: &MailLimits,
    origins: &[String],
) -> Result<Part, PartError> {
    let obj = value
        .as_object()
        .ok_or_else(|| PartError::Invalid("each part must be an object".into()))?;
    let present: Vec<&str> = ["text", "raw", "url", "data"]
        .into_iter()
        .filter(|k| obj.get(*k).is_some_and(|v| !v.is_null()))
        .collect();
    if present.len() != 1 {
        return Err(PartError::Invalid(
            "a part needs exactly one of text, raw, url, data".into(),
        ));
    }
    let kind = present[0];
    let mut part = Part {
        kind: kind.to_string(),
        text: None,
        data: None,
        raw: None,
        url: None,
        blob_id: None,
        media_type: str_field(obj, "mediaType")?,
        filename: str_field(obj, "filename")?,
        size_bytes: 0,
        sha256: None,
        metadata: strip_reserved(obj.get("metadata")),
    };
    match kind {
        "text" => {
            let t = str_field(obj, "text")?.unwrap_or_default();
            part.size_bytes = t.len() as i64;
            part.text = Some(t);
        }
        "data" => {
            let d = obj["data"].clone();
            part.size_bytes = d.to_string().len() as i64;
            part.data = Some(d);
        }
        "url" => {
            let u = str_field(obj, "url")?.unwrap_or_default();
            if u.len() > 2048 || !url::Url::parse(&u).is_ok_and(|p| p.scheme() == "https") {
                return Err(PartError::Invalid(
                    "part url must be an absolute https URL".into(),
                ));
            }
            part.blob_id = blob_ref(&u, origins);
            part.url = Some(u);
        }
        _ => {
            let encoded = str_field(obj, "raw")?.unwrap_or_default();
            let bytes = BASE64
                .decode(encoded.as_bytes())
                .map_err(|_| PartError::Invalid("part raw must be base64".into()))?;
            part.size_bytes = bytes.len() as i64;
            part.sha256 = Some(hex_sha256(&bytes));
            part.raw = Some(bytes);
        }
    }
    if part.inline_bytes() > limits.max_inline_part_bytes {
        return Err(PartError::TooLarge(format!(
            "a part exceeds {} bytes",
            limits.max_inline_part_bytes
        )));
    }
    Ok(part)
}

pub fn parse_all(
    values: &[Value],
    limits: &MailLimits,
    origins: &[String],
) -> Result<Vec<Part>, PartError> {
    if values.is_empty() {
        return Err(PartError::Invalid(
            "a message needs at least one part".into(),
        ));
    }
    if values.len() > limits.max_parts {
        return Err(PartError::TooLarge(format!(
            "a message carries at most {} parts",
            limits.max_parts
        )));
    }
    let parts = values
        .iter()
        .map(|v| parse_a2a(v, limits, origins))
        .collect::<Result<Vec<_>, _>>()?;
    check_total(&parts, limits)?;
    Ok(parts)
}

pub fn check_total(parts: &[Part], limits: &MailLimits) -> Result<(), PartError> {
    let total: usize = parts.iter().map(Part::inline_bytes).sum();
    if total > limits.max_message_bytes {
        return Err(PartError::TooLarge(format!(
            "a message exceeds {} bytes",
            limits.max_message_bytes
        )));
    }
    Ok(())
}

pub fn hex_sha256(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

/// Plain-text projection kept in `mail.messages.body`: the text parts, in
/// order, joined by a blank line.
pub fn body_projection(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|p| p.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `body_format` for a projection: the single text part's media type, else text.
pub fn body_format(parts: &[Part]) -> &'static str {
    let texts: Vec<&Part> = parts.iter().filter(|p| p.kind == "text").collect();
    match texts.as_slice() {
        [only] => match only.media_type.as_deref() {
            Some("text/markdown") => "markdown",
            Some("application/json") => "json",
            _ => "text",
        },
        _ => "text",
    }
}

pub fn media_type_for_format(format: &str) -> &'static str {
    match format {
        "markdown" => "text/markdown",
        "json" => "application/json",
        _ => "text/plain",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: &str = "https://neutronid.ai";

    fn b() -> Vec<String> {
        vec![B.to_string()]
    }

    fn limits() -> MailLimits {
        MailLimits::default()
    }

    #[test]
    fn exactly_one_content_field() {
        assert!(parse_a2a(&json!({"text": "hi"}), &limits(), &b()).is_ok());
        assert!(parse_a2a(&json!({"text": "hi", "data": 1}), &limits(), &b()).is_err());
        assert!(parse_a2a(&json!({"mediaType": "text/plain"}), &limits(), &b()).is_err());
        assert!(
            parse_a2a(
                &json!({"kind": "text", "text": "v0.3 shape"}),
                &limits(),
                &b()
            )
            .is_ok()
        );
    }

    #[test]
    fn raw_round_trips_with_hash_and_reserved_metadata_is_stripped() {
        let p = parse_a2a(
            &json!({"raw": BASE64.encode(b"abc"), "filename": "a.bin",
                    "metadata": {"neutronid.ai/sender": "did:web:spoof", "x": 1}}),
            &limits(),
            &b(),
        )
        .unwrap();
        assert_eq!(p.raw.as_deref(), Some(&b"abc"[..]));
        assert_eq!(p.size_bytes, 3);
        assert_eq!(p.metadata, json!({"x": 1}));
        let out = p.to_a2a();
        assert_eq!(out["raw"], json!(BASE64.encode(b"abc")));
        assert_eq!(
            out["metadata"]["neutronid.ai/sha256"],
            json!(hex_sha256(b"abc"))
        );
    }

    #[test]
    fn limits_apply_per_part_count_and_total() {
        let mut l = limits();
        l.max_inline_part_bytes = 4;
        assert!(matches!(
            parse_a2a(&json!({"text": "12345"}), &l, &b()),
            Err(PartError::TooLarge(_))
        ));
        assert!(parse_a2a(&json!({"text": "1234"}), &l, &b()).is_ok());
        l.max_parts = 2;
        let three = vec![json!({"text": "a"}); 3];
        assert!(matches!(
            parse_all(&three, &l, &b()),
            Err(PartError::TooLarge(_))
        ));
        l.max_message_bytes = 5;
        let two = vec![json!({"text": "abc"}), json!({"text": "abc"})];
        assert!(matches!(
            parse_all(&two, &l, &b()),
            Err(PartError::TooLarge(_))
        ));
    }

    #[test]
    fn metadata_names_and_types_count_and_urls_must_be_https() {
        let mut l = limits();
        l.max_inline_part_bytes = 20;
        assert!(
            parse_a2a(
                &json!({"text": "hi", "metadata": {"k": "x".repeat(30)}}),
                &l,
                &b()
            )
            .is_err()
        );
        assert!(parse_a2a(&json!({"text": "hi", "filename": "f".repeat(30)}), &l, &b()).is_err());
        assert!(
            parse_a2a(
                &json!({"text": "hi", "mediaType": "t".repeat(30)}),
                &l,
                &b()
            )
            .is_err()
        );
        assert!(parse_a2a(&json!({"text": "hi"}), &l, &b()).is_ok());
        let l = limits();
        assert!(parse_a2a(&json!({"url": "http://example.com/a"}), &l, &b()).is_err());
        assert!(parse_a2a(&json!({"url": "ftp://example.com/a"}), &l, &b()).is_err());
        assert!(parse_a2a(&json!({"url": "https://example.com/a"}), &l, &b()).is_ok());
    }

    #[test]
    fn a_listing_leaves_raw_bytes_out() {
        let p = parse_a2a(&json!({"raw": BASE64.encode(b"abc")}), &limits(), &b()).unwrap();
        let listed = p.to_a2a_without_raw();
        assert_eq!(listed["raw"], json!(""));
        assert_eq!(listed["metadata"]["neutronid.ai/omitted"], json!(true));
        assert_eq!(listed["metadata"]["neutronid.ai/size"], json!(3));
    }

    #[test]
    fn recognises_blob_urls_only_by_path_and_ulid() {
        let id = crate::ids::new_ulid();
        assert_eq!(
            blob_ref(&format!("https://neutronid.ai{BLOB_PATH}{id}"), &b()),
            Some(id)
        );
        assert_eq!(blob_ref("https://example.com/file.pdf", &b()), None);
        assert_eq!(
            blob_ref(&format!("https://neutronid.ai{BLOB_PATH}not-a-ulid"), &b()),
            None
        );
        let id = crate::ids::new_ulid();
        for lookalike in [
            format!("https://evil.example{BLOB_PATH}{id}"),
            format!("http://neutronid.ai{BLOB_PATH}{id}"),
            format!("https://neutronid.ai:8443{BLOB_PATH}{id}"),
            format!("https://neutronid.ai{BLOB_PATH}{id}?x=1"),
        ] {
            assert_eq!(blob_ref(&lookalike, &b()), None, "{lookalike}");
        }
    }

    #[test]
    fn blob_ref_accepts_every_configured_origin_and_nothing_else() {
        let id = "01J00000000000000000000000";
        let origins = vec![
            "https://neutronid.ai".to_string(),
            "https://auth.neutronid.ai".to_string(),
        ];
        for host in ["https://neutronid.ai", "https://auth.neutronid.ai"] {
            assert_eq!(
                blob_ref(&format!("{host}{BLOB_PATH}{id}"), &origins).as_deref(),
                Some(id)
            );
        }
        for host in [
            "https://evil.example",
            "http://neutronid.ai",
            "https://neutronid.ai:8443",
        ] {
            assert_eq!(
                blob_ref(&format!("{host}{BLOB_PATH}{id}"), &origins),
                None,
                "{host}"
            );
        }
    }
}
