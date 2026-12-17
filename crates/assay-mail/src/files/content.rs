//! What a download may claim to be (§7.3): an inert-type allowlist, the
//! paired response overrides, and RFC 6266 / RFC 5987 filenames.

use super::object_store::GetOverrides;

pub const OCTET_STREAM: &str = "application/octet-stream";

const INERT: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/heic",
    "image/heif",
    "image/tiff",
    "image/x-adobe-dng",
    "image/x-canon-cr2",
    "image/x-canon-cr3",
    "image/x-nikon-nef",
    "image/x-sony-arw",
    "image/x-fuji-raf",
    "video/mp4",
    "video/quicktime",
    "video/webm",
    "video/x-matroska",
    "audio/mpeg",
    "audio/mp4",
    "audio/ogg",
    "audio/wav",
    "audio/flac",
    "application/pdf",
    "text/plain",
    "text/csv",
    "application/json",
    "application/zip",
];

/// The declared type when it is on the inert allowlist, else octet-stream.
/// Parameters (`; charset=`) are dropped before the comparison.
pub fn inert_type(declared: &str) -> &'static str {
    let essence = declared
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    INERT
        .iter()
        .find(|t| **t == essence)
        .copied()
        .unwrap_or(OCTET_STREAM)
}

/// Always `attachment`, with an ASCII fallback name and the exact name as
/// RFC 5987 `filename*`, so no filename can drop or split the header.
pub fn content_disposition(name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | ';' | '%') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// Both overrides, always together (§7.3).
pub fn overrides(media_type: &str, name: &str) -> GetOverrides {
    GetOverrides {
        content_type: inert_type(media_type).to_string(),
        content_disposition: content_disposition(name),
    }
}

/// A best-effort type from the first bytes, recorded as `detected_type`.
pub fn sniff(head: &[u8]) -> Option<&'static str> {
    let starts = |sig: &[u8]| head.starts_with(sig);
    if starts(b"\xFF\xD8\xFF") {
        Some("image/jpeg")
    } else if starts(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if starts(b"GIF8") {
        Some("image/gif")
    } else if starts(b"%PDF-") {
        Some("application/pdf")
    } else if starts(b"PK\x03\x04") {
        Some("application/zip")
    } else if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else if head.len() >= 12 && &head[4..8] == b"ftyp" {
        Some(match &head[8..12] {
            b"qt  " => "video/quicktime",
            b"heic" | b"heix" | b"mif1" => "image/heic",
            b"avif" => "image/avif",
            _ => "video/mp4",
        })
    } else if starts(b"\x1A\x45\xDF\xA3") {
        Some("video/x-matroska")
    } else if starts(b"II*\0") || starts(b"MM\0*") {
        Some("image/tiff")
    } else if starts(b"<") || starts(b"\xEF\xBB\xBF<") {
        Some("text/html")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_types_never_pass_the_allowlist() {
        for t in [
            "text/html",
            "image/svg+xml",
            "application/xhtml+xml",
            "application/xml",
            "text/xml",
            "application/javascript",
            "TEXT/HTML; charset=utf-8",
        ] {
            assert_eq!(inert_type(t), OCTET_STREAM, "{t}");
        }
        assert_eq!(inert_type("Video/MP4"), "video/mp4");
        assert_eq!(inert_type("text/plain; charset=utf-8"), "text/plain");
    }

    #[test]
    fn filenames_keep_one_attachment_header() {
        let v = content_disposition("rapport \u{e9}t\u{e9} \"v2\";.pdf");
        assert!(
            v.starts_with("attachment; filename=\"rapport__t___v2__.pdf\""),
            "{v}"
        );
        assert!(v.ends_with("filename*=UTF-8''rapport%20%C3%A9t%C3%A9%20%22v2%22%3B.pdf"));
        assert_eq!(content_disposition("a\r\nb").lines().count(), 1);
        let o = overrides("text/html", "x.html");
        assert_eq!(o.content_type, OCTET_STREAM);
        assert!(o.content_disposition.starts_with("attachment;"));
    }

    #[test]
    fn sniffs_common_magic() {
        assert_eq!(sniff(b"\xFF\xD8\xFF\xE0rest"), Some("image/jpeg"));
        assert_eq!(sniff(b"\0\0\0\x18ftypqt  "), Some("video/quicktime"));
        assert_eq!(sniff(b"<html>"), Some("text/html"));
        assert_eq!(sniff(b"plain"), None);
    }
}
