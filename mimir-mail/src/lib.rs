//! Deterministic email parsing for Mimir's mail sense.
//!
//! Apple Mail stores each message as an `.emlx` file: a decimal byte count on
//! the first line, then the RFC 822 message, then an XML plist. This crate
//! parses that wrapper and the message itself (headers, RFC 2047 encoded
//! words, MIME multipart bodies, quoted-printable/base64 transfer encodings,
//! and a bounded HTML-to-text fallback) without network or system access, so
//! it is fully testable and safe to run on untrusted mail.
//!
//! Everything is bounded: inputs are capped by the caller, body text is
//! truncated to [`MAX_BODY_CHARS`], and MIME recursion is depth-limited.

#![deny(unsafe_code)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Maximum characters kept from an email body.
pub const MAX_BODY_CHARS: usize = 20_000;
/// Maximum MIME nesting depth followed while extracting text.
const MAX_MIME_DEPTH: usize = 5;
/// Maximum parts visited in one message.
const MAX_MIME_PARTS: usize = 100;

/// Errors returned when a message cannot be parsed at all.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailParseError {
    /// The input was empty.
    #[error("empty message")]
    Empty,
    /// No header block was found.
    #[error("message has no headers")]
    NoHeaders,
}

/// The deterministic parts of a parsed email.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedEmail {
    /// RFC 822 `Message-ID` header, trimmed (angle brackets kept).
    pub message_id: Option<String>,
    /// RFC 822 `In-Reply-To` header, trimmed.
    pub in_reply_to: Option<String>,
    /// Decoded subject (`(no subject)` when absent).
    pub subject: String,
    /// Sender display name, when the From header carries one.
    pub from_name: Option<String>,
    /// Sender address (the part inside angle brackets, or the whole From).
    pub from_email: String,
    /// Decoded `To` header value.
    pub to: String,
    /// Parsed `Date` header in UTC.
    pub date: Option<DateTime<Utc>>,
    /// Plain-text body (HTML converted to text when no plain part exists).
    pub body_text: String,
}

/// Parse an Apple Mail `.emlx` file's bytes.
///
/// The first line is normally the decimal byte count of the RFC 822 message.
/// A raw RFC 822 message (no count line) is also accepted.
pub fn parse_emlx(bytes: &[u8]) -> Result<ParsedEmail, MailParseError> {
    let (first_line, rest) = split_first_line(bytes);
    if let Ok(text) = std::str::from_utf8(first_line)
        && let Ok(count) = text.trim().parse::<usize>()
    {
        let end = count.min(rest.len());
        return parse_message(&rest[..end]);
    }
    parse_message(bytes)
}

/// Parse a raw RFC 822 message.
pub fn parse_message(bytes: &[u8]) -> Result<ParsedEmail, MailParseError> {
    if bytes.is_empty() {
        return Err(MailParseError::Empty);
    }
    let normalized = normalize_newlines(&String::from_utf8_lossy(bytes));
    let (headers_text, body_text) = match normalized.split_once("\n\n") {
        Some((headers, body)) => (headers, body),
        None => (normalized.as_str(), ""),
    };
    let headers = parse_headers(headers_text);
    if headers.is_empty() {
        return Err(MailParseError::NoHeaders);
    }
    let get = |name: &str| -> Option<&str> {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };

    let subject = get("subject")
        .map(decode_rfc2047)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "(no subject)".to_string());
    let from_raw = get("from").map(decode_rfc2047).unwrap_or_default();
    let (from_name, from_email) = parse_address(&from_raw);
    let to = get("to")
        .map(decode_rfc2047)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let message_id = get("message-id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let in_reply_to = get("in-reply-to")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let date = get("date").and_then(parse_date);
    let body_text = extract_body(&headers, body_text)
        .chars()
        .take(MAX_BODY_CHARS)
        .collect();

    Ok(ParsedEmail {
        message_id,
        in_reply_to,
        subject,
        from_name,
        from_email,
        to,
        date,
        body_text,
    })
}

/// A one-line preview of text: whitespace collapsed and truncated with `…`.
pub fn snippet(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", preview.trim_end())
    } else {
        preview
    }
}

fn split_first_line(bytes: &[u8]) -> (&[u8], &[u8]) {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(index) => (&bytes[..index], &bytes[index + 1..]),
        None => (bytes, &[][..]),
    }
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn parse_headers(text: &str) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            if !name.is_empty() {
                headers.push((name, value.trim().to_string()));
            }
        }
    }
    headers
}

/// Parse `Name <email>` or `email` into `(name, email)`.
fn parse_address(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    if let (Some(start), Some(end)) = (trimmed.rfind('<'), trimmed.rfind('>'))
        && start < end
    {
        let email = trimmed[start + 1..end].trim().to_string();
        let name = trimmed[..start].trim().trim_matches('"').trim().to_string();
        let name = if name.is_empty() { None } else { Some(name) };
        return (name, email);
    }
    (None, trimmed.to_string())
}

fn parse_date(raw: &str) -> Option<DateTime<Utc>> {
    // Drop trailing comments such as "(BST)" and normalise whitespace.
    let mut cleaned = raw.trim().to_string();
    if let Some(start) = cleaned.find('(') {
        cleaned.truncate(start);
    }
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    DateTime::parse_from_rfc2822(cleaned.trim())
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

struct PartInfo {
    mime: String,
    params: Vec<(String, String)>,
    encoding: String,
    is_attachment: bool,
}

impl PartInfo {
    fn param(&self, key: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }
}

fn part_info(headers: &[(String, String)]) -> PartInfo {
    let get = |name: &str| -> Option<&str> {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let (mime, params) = parse_content_type(get("content-type").unwrap_or("text/plain"));
    let encoding = get("content-transfer-encoding")
        .unwrap_or("7bit")
        .trim()
        .to_ascii_lowercase();
    let disposition = get("content-disposition")
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_attachment =
        disposition.starts_with("attachment") || params.iter().any(|(key, _)| key == "name");
    PartInfo {
        mime,
        params,
        encoding,
        is_attachment,
    }
}

fn parse_content_type(raw: &str) -> (String, Vec<(String, String)>) {
    let mut parts = raw.split(';');
    let mime = parts
        .next()
        .unwrap_or("text/plain")
        .trim()
        .to_ascii_lowercase();
    let mut params = Vec::new();
    for part in parts {
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().trim_matches('"').to_string();
            if !key.is_empty() {
                params.push((key, value));
            }
        }
    }
    (mime, params)
}

struct BodyCollector {
    plain: Option<String>,
    html: Option<String>,
    visited: usize,
}

impl BodyCollector {
    fn collect(&mut self, headers: &[(String, String)], body: &str, depth: usize) {
        if depth > MAX_MIME_DEPTH || self.visited >= MAX_MIME_PARTS {
            return;
        }
        self.visited += 1;
        let info = part_info(headers);
        if info.is_attachment {
            return;
        }
        if info.mime.starts_with("multipart/") {
            let Some(boundary) = info.param("boundary").map(str::to_string) else {
                return;
            };
            for part in split_multipart(body, &boundary) {
                let (part_headers, part_body) = match part.split_once("\n\n") {
                    Some((headers, body)) => (parse_headers(headers), body),
                    None => (parse_headers(&part), ""),
                };
                self.collect(&part_headers, part_body, depth + 1);
            }
            return;
        }
        let chars = info.param("charset").unwrap_or("utf-8");
        let decoded = decode_transfer(&info.encoding, body, chars);
        match info.mime.as_str() {
            "text/plain" if self.plain.is_none() => self.plain = Some(decoded),
            "text/html" if self.html.is_none() => self.html = Some(html_to_text(&decoded)),
            _ => {}
        }
    }
}

fn extract_body(headers: &[(String, String)], body: &str) -> String {
    let mut collector = BodyCollector {
        plain: None,
        html: None,
        visited: 0,
    };
    collector.collect(headers, body, 0);
    let text = collector.plain.or(collector.html).unwrap_or_default();
    text.trim_matches('\n').trim().to_string()
}

fn split_multipart(body: &str, boundary: &str) -> Vec<String> {
    let open = format!("--{boundary}");
    let close = format!("--{boundary}--");
    let mut parts = Vec::new();
    let mut current: Option<String> = None;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if trimmed == open {
            if let Some(part) = current.take() {
                parts.push(part);
            }
            current = Some(String::new());
            continue;
        }
        if trimmed == close {
            if let Some(part) = current.take() {
                parts.push(part);
            }
            break;
        }
        if let Some(buffer) = current.as_mut() {
            buffer.push_str(line);
        }
    }
    if let Some(part) = current {
        parts.push(part);
    }
    parts
}

fn decode_transfer(encoding: &str, body: &str, charset: &str) -> String {
    match encoding {
        "base64" => bytes_to_string(&decode_base64(body), charset),
        "quoted-printable" => bytes_to_string(&decode_quoted_printable(body), charset),
        _ => body.to_string(),
    }
}

fn bytes_to_string(bytes: &[u8], charset: &str) -> String {
    let charset = charset.to_ascii_lowercase();
    if charset.contains("8859-1") || charset.contains("windows-1252") {
        return bytes.iter().map(|&b| b as char).collect();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_quoted_printable(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'=' {
            out.push(bytes[index]);
            index += 1;
            continue;
        }
        // Soft line break: "=\n".
        if bytes.get(index + 1) == Some(&b'\n') {
            index += 2;
            continue;
        }
        if let (Some(high), Some(low)) = (bytes.get(index + 1), bytes.get(index + 2))
            && let (Some(h), Some(l)) = (hex_value(*high), hex_value(*low))
        {
            out.push(h * 16 + l);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_base64(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    out
}

fn decode_rfc2047(input: &str) -> String {
    if !input.contains("=?") {
        return input.to_string();
    }
    #[derive(Debug)]
    enum Token {
        Text(String),
        Word(String),
    }
    let mut tokens: Vec<Token> = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find("=?") {
        if start > 0 {
            tokens.push(Token::Text(rest[..start].to_string()));
        }
        let after = &rest[start + 2..];
        let Some((charset, after_charset)) = after.split_once('?') else {
            tokens.push(Token::Text(rest.to_string()));
            rest = "";
            break;
        };
        let mut chars = after_charset.chars();
        let encoding = chars.next();
        let after_encoding = chars.as_str();
        let Some(payload) = after_encoding.strip_prefix('?') else {
            tokens.push(Token::Text(rest[..start + 2].to_string()));
            rest = &rest[start + 2..];
            continue;
        };
        let Some(end) = payload.find("?=") else {
            tokens.push(Token::Text(rest[..start + 2].to_string()));
            rest = &rest[start + 2..];
            continue;
        };
        let encoded = &payload[..end];
        let decoded = match encoding {
            Some('B') | Some('b') => bytes_to_string(&decode_base64(encoded), charset),
            Some('Q') | Some('q') => {
                let bytes = decode_quoted_printable(&encoded.replace('_', " "));
                bytes_to_string(&bytes, charset)
            }
            _ => payload[..end + 2].to_string(),
        };
        tokens.push(Token::Word(decoded));
        rest = &payload[end + 2..];
    }
    if !rest.is_empty() {
        tokens.push(Token::Text(rest.to_string()));
    }
    // Whitespace-only text between two decoded words is dropped (RFC 2047).
    let mut out = String::new();
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Text(text) => {
                let between_words = text.trim().is_empty()
                    && index > 0
                    && index + 1 < tokens.len()
                    && matches!(tokens[index - 1], Token::Word(_))
                    && matches!(tokens[index + 1], Token::Word(_));
                if !between_words {
                    out.push_str(text);
                }
            }
            Token::Word(text) => out.push_str(text),
        }
    }
    out
}

/// Convert simple HTML to readable text: drop script/style, turn block tags
/// into line breaks, strip tags, decode common entities.
pub fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut stripped = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            for tag in ["<script", "<style"] {
                if lower[index..].starts_with(tag)
                    && let Some(close) = lower[index..].find(&format!("</{}>", &tag[1..]))
                {
                    index += close + tag.len() + 2;
                    break;
                }
            }
            if index < bytes.len() && bytes[index] == b'<' {
                match lower[index..].find('>') {
                    Some(end) => {
                        let tag_text = &lower[index..index + end + 1];
                        let is_break = [
                            "<br", "<p", "</p", "<div", "</div", "<li", "</li", "<tr", "</tr",
                            "<h1", "<h2", "<h3", "<h4", "</h",
                        ]
                        .iter()
                        .any(|marker| tag_text.starts_with(marker));
                        if is_break {
                            stripped.push('\n');
                        }
                        index += end + 1;
                    }
                    None => break,
                }
            }
            continue;
        }
        // Byte-wise copy; non-ASCII bytes are copied as-is (input is UTF-8).
        let ch = html[index..].chars().next().unwrap_or(' ');
        stripped.push(ch);
        index += ch.len_utf8();
    }
    let decoded = decode_entities(&stripped);
    let mut lines: Vec<String> = Vec::new();
    for line in decoded.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
        } else {
            lines.push(collapsed);
        }
    }
    lines.join("\n").trim().to_string()
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end];
        let replacement = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = replacement {
            out.push(ch);
            rest = &after[end + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = "From: Alice Smith <alice@example.com>\r\n\
To: Bob <bob@example.com>\r\n\
Subject: Hello there\r\n\
Date: Mon, 15 Dec 2025 09:30:00 +0000\r\n\
Message-Id: <msg-1@example.com>\r\n\
\r\n\
Plain body line one.\r\nLine two.\r\n";

    #[test]
    fn parses_a_simple_rfc822_message() {
        let parsed = parse_message(SIMPLE.as_bytes()).unwrap();
        assert_eq!(parsed.subject, "Hello there");
        assert_eq!(parsed.from_name.as_deref(), Some("Alice Smith"));
        assert_eq!(parsed.from_email, "alice@example.com");
        assert_eq!(parsed.to, "Bob <bob@example.com>");
        assert_eq!(parsed.message_id.as_deref(), Some("<msg-1@example.com>"));
        assert_eq!(
            parsed.date.unwrap().to_rfc3339(),
            "2025-12-15T09:30:00+00:00"
        );
        assert_eq!(parsed.body_text, "Plain body line one.\nLine two.");
    }

    #[test]
    fn parses_the_apple_emlx_wrapper_and_tolerates_truncation() {
        let emlx = format!("{}\n{}", SIMPLE.len(), SIMPLE);
        let parsed = parse_emlx(emlx.as_bytes()).unwrap();
        assert_eq!(parsed.subject, "Hello there");

        // Raw message without a count line still parses.
        let raw = parse_emlx(SIMPLE.as_bytes()).unwrap();
        assert_eq!(raw.subject, "Hello there");

        // A count larger than the remaining bytes (truncated download).
        let truncated = format!("{}\n{}", SIMPLE.len() + 1000, SIMPLE);
        assert_eq!(
            parse_emlx(truncated.as_bytes()).unwrap().subject,
            "Hello there"
        );
    }

    #[test]
    fn decodes_rfc2047_encoded_words_and_folded_headers() {
        let raw = "From: =?utf-8?Q?Jos=C3=A9_Garc=C3=ADa?= <jose@example.com>\n\
Subject: =?utf-8?B?VGlja2V0cyBnbyBvbiBzYWxl?= =?utf-8?Q?_tomorrow?=\n\
Date: Tue, 16 Dec 2025 10:00:00 +0100 (CET)\n\
\n\
Body\n";
        let parsed = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(parsed.from_name.as_deref(), Some("José García"));
        assert_eq!(parsed.from_email, "jose@example.com");
        assert_eq!(parsed.subject, "Tickets go on sale tomorrow");
        assert_eq!(
            parsed.date.unwrap().to_rfc3339(),
            "2025-12-16T09:00:00+00:00"
        );
    }

    #[test]
    fn multipart_alternative_prefers_plain_text_and_decodes_quoted_printable() {
        let raw = concat!(
            "From: sender@example.com\n",
            "Subject: Trip\n",
            "Content-Type: multipart/alternative;\n",
            "\tboundary=\"BOUND\"\n",
            "\n",
            "--BOUND\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "Content-Transfer-Encoding: quoted-printable\n",
            "\n",
            "Your flight is at 10:30=C2=A0am.=\n",
            " Bring a passport.\n",
            "--BOUND\n",
            "Content-Type: text/html; charset=utf-8\n",
            "\n",
            "<p>HTML version</p>\n",
            "--BOUND--\n",
        );
        let parsed = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(
            parsed.body_text,
            "Your flight is at 10:30\u{a0}am. Bring a passport."
        );
    }

    #[test]
    fn html_only_messages_are_converted_to_text() {
        let raw = concat!(
            "From: <shop@example.com>\n",
            "Subject: Sale\n",
            "Content-Type: text/html; charset=utf-8\n",
            "Content-Transfer-Encoding: base64\n",
            "\n",
            "PHA+SGVsbG8gPGI+d29ybGQ8L2I+PC9wPjxzY3JpcHQ+YWxlcnQoMSk8L3NjcmlwdD48cD5UaWNr\n",
            "ZXRzIGdvIG9uIHNhbGUgJmFtcDsgbm93LjwvcD4=\n",
        );
        let parsed = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(parsed.subject, "Sale");
        assert_eq!(parsed.from_email, "shop@example.com");
        assert_eq!(parsed.from_name, None);
        assert_eq!(parsed.body_text, "Hello world\n\nTickets go on sale & now.");
    }

    #[test]
    fn attachments_are_skipped() {
        let raw = concat!(
            "From: sender@example.com\n",
            "Subject: With attachment\n",
            "Content-Type: multipart/mixed; boundary=\"MIX\"\n",
            "\n",
            "--MIX\n",
            "Content-Type: text/plain\n",
            "\n",
            "See attached.\n",
            "--MIX\n",
            "Content-Type: text/plain; name=\"notes.txt\"\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\n",
            "\n",
            "SECRET ATTACHMENT TEXT\n",
            "--MIX--\n",
        );
        let parsed = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(parsed.body_text, "See attached.");
    }

    #[test]
    fn missing_subject_and_malformed_inputs_are_handled() {
        let parsed = parse_message(b"From: a@b.c\n\nBody").unwrap();
        assert_eq!(parsed.subject, "(no subject)");
        assert_eq!(parsed.date, None);
        assert!(matches!(parse_message(b""), Err(MailParseError::Empty)));
        assert!(matches!(
            parse_message(b"just some text without headers"),
            Err(MailParseError::NoHeaders)
        ));
    }

    #[test]
    fn body_is_bounded_and_snippet_collapses_whitespace() {
        let raw = format!(
            "From: a@b.c\nSubject: Big\n\n{}",
            "x".repeat(MAX_BODY_CHARS + 500)
        );
        let parsed = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(parsed.body_text.chars().count(), MAX_BODY_CHARS);
        assert_eq!(snippet("  Hello\n\n  world  ", 20), "Hello world");
        assert_eq!(snippet("abcdefghij", 5), "abcde…");
    }

    #[test]
    fn html_entities_and_numeric_references_decode() {
        let text = html_to_text("<p>A &lt; B &amp; &#67; &#x44;</p>");
        assert_eq!(text, "A < B & C D");
    }
}
