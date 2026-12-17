//! The few S3 XML answers the store reads, picked apart by tag. S3
//! documents are flat and namespaced only on the root, so a tag scan is
//! enough and avoids an XML dependency.

pub fn blocks<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let body = &rest[start + open.len()..];
        let Some(end) = body.find(&close) else { break };
        out.push(&body[..end]);
        rest = &body[end + close.len()..];
    }
    out
}

pub fn tag(xml: &str, name: &str) -> Option<String> {
    blocks(xml, name).first().map(|v| unescape(v.trim()))
}

pub fn error_code(xml: &str) -> Option<String> {
    let err = blocks(xml, "Error").into_iter().next()?;
    tag(err, "Code")
}

pub fn escape(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn unescape(v: &str) -> String {
    v.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#34;", "\"")
        .replace("&amp;", "&")
}

pub fn timestamp(v: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(v)
        .ok()
        .map(|d| d.timestamp_millis() as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_parts_errors_and_times() {
        let doc = "<ListPartsResult><IsTruncated>false</IsTruncated>\
            <Part><PartNumber>1</PartNumber><ETag>&quot;abc&quot;</ETag><Size>5</Size></Part>\
            <Part><PartNumber>2</PartNumber><ETag>&quot;def&quot;</ETag><Size>6</Size></Part>\
            </ListPartsResult>";
        let parts = blocks(doc, "Part");
        assert_eq!(parts.len(), 2);
        assert_eq!(tag(parts[1], "ETag").as_deref(), Some("\"def\""));
        assert_eq!(
            error_code("<Error><Code>SlowDown</Code></Error>").as_deref(),
            Some("SlowDown")
        );
        assert_eq!(error_code(doc), None);
        assert_eq!(timestamp("2026-12-17T09:12:00.000Z"), Some(1_797_498_720.0));
        assert_eq!(escape("\"a&b\""), "&quot;a&amp;b&quot;");
    }
}
