//! Apple Mail local store reader: deterministic scanning of `.emlx` files.
//!
//! Apple Mail stores each message as an `.emlx` file under
//! `~/Library/Mail/V<n>/<account-uuid>/<Mailbox>.mbox/...`. Reading it needs
//! no network and no credentials, but on macOS the Mimir process must be
//! granted Full Disk Access. Two operations live here:
//!
//! * [`sync_mail_store`] indexes inbox mail into the ledger's bounded email
//!   table (metadata + snippet) so the scheduler can emit `email_received`
//!   triggers. Unchanged files (same path + mtime) are skipped.
//! * [`search_mail_store`] parses received-mail folders on demand for the
//!   typed `email_search` tool, so deep searches see archived mail without
//!   ingesting the whole mailbox into the ledger or Hindsight.
//!
//! Every read is bounded (`MAX_EMLX_BYTES`) and every folder/file walk is
//! sorted for deterministic results.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use mimir_agency::AgencyError;
use mimir_agency::Ledger;
use mimir_agency::email::email_stable_id;
use mimir_mail::{parse_emlx, snippet};
use serde::{Deserialize, Serialize};
use tracing::debug;

/// Maximum bytes read from one `.emlx` file. Text parts appear near the top;
/// large attachments deeper in the file are ignored.
pub const MAX_EMLX_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum emails parsed in one search call.
const MAX_SEARCH_FILES: usize = 5000;
/// Maximum bytes read across all files in one search call (128 MiB).
const MAX_SEARCH_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum email files visited in one sync pass.
const MAX_SYNC_FILES: usize = 20_000;
/// Snippet characters stored in the ledger and shown in search results.
const LEDGER_SNIPPET_CHARS: usize = 320;
const MAX_SUBJECT_CHARS: usize = 300;
const MAX_ADDRESS_CHARS: usize = 320;

/// Folders that do not contain received mail and are skipped by search.
const SKIPPED_FOLDERS: &[&str] = &[
    "drafts",
    "sent",
    "sent items",
    "sent mail",
    "outbox",
    "sendlater",
    "deleted items",
    "deleted messages",
    "bin",
    "trash",
    "spam",
    "junk",
    "junk email",
    "sync issues",
    "conversation history",
    "recovered messages",
    "notes",
    "tasks",
    "rss feeds",
];

/// Outcome of one inbox sync pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSyncReport {
    /// Email files discovered in inbox mailboxes.
    pub files: usize,
    /// Files skipped because their path and mtime were already indexed.
    pub skipped_unchanged: usize,
    /// Files parsed successfully.
    pub parsed: usize,
    /// New email records inserted.
    pub new: usize,
    /// Existing records updated.
    pub updated: usize,
    /// Files that could not be read or parsed.
    pub errors: usize,
}

struct MailboxDesc {
    account: String,
    folder: String,
    path: PathBuf,
}

/// List inbox mailboxes under an Apple Mail root (or a fixture directory).
fn inbox_mailboxes(root: &Path) -> Vec<MailboxDesc> {
    let mut out = Vec::new();
    for version_dir in version_dirs(root) {
        let Ok(entries) = std::fs::read_dir(&version_dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let account_dir = entry.path();
            if !account_dir.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "MailData" {
                continue;
            }
            let top = top_level_names(&account_dir);
            let account = account_label(&name, &top);
            for folder_name in &top {
                if folder_name.eq_ignore_ascii_case("inbox.mbox") {
                    out.push(MailboxDesc {
                        account: account.clone(),
                        folder: "Inbox".to_string(),
                        path: account_dir.join(folder_name),
                    });
                }
            }
        }
    }
    out
}

/// `~/Library/Mail` holds `V10` style directories; accept a root that is
/// already a version directory too.
fn version_dirs(root: &Path) -> Vec<PathBuf> {
    let mut versions: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_version = name
                .strip_prefix('V')
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
            if is_version && entry.path().is_dir() {
                versions.push(entry.path());
            }
        }
    }
    if versions.is_empty() {
        vec![root.to_path_buf()]
    } else {
        versions.sort();
        versions
    }
}

fn top_level_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Heuristic human label for an Apple Mail account directory: Exchange/EWS
/// mailboxes carry `Sync Issues`/`Junk Email`, Gmail carries `[Gmail]`.
fn account_label(uuid: &str, top_level: &[String]) -> String {
    let lower: Vec<String> = top_level
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    if lower.iter().any(|name| name.contains("[gmail]")) {
        return "gmail".to_string();
    }
    if lower
        .iter()
        .any(|name| name.contains("sync issues") || name.contains("junk email"))
    {
        return "outlook".to_string();
    }
    if lower.iter().any(|name| name.contains("recovered messages")) {
        return "gmail-recovered".to_string();
    }
    format!("account-{}", uuid.chars().take(8).collect::<String>())
}

/// Recursively list `.emlx`/`.partial.emlx` files under a directory, sorted.
fn emlx_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if entry.file_name().to_string_lossy().ends_with(".emlx") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn file_mtime(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn mtime_datetime(mtime: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_opt(mtime, 0).single()
}

fn read_bounded(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buffer = Vec::new();
    file.take(limit).read_to_end(&mut buffer)?;
    Ok(buffer)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Scan inbox mailboxes and upsert new or changed emails into the ledger.
pub async fn sync_mail_store(
    root: &Path,
    ledger: &Ledger,
    now: DateTime<Utc>,
) -> Result<MailSyncReport, AgencyError> {
    let known = ledger.email_source_mtimes().await?;
    let mut report = MailSyncReport::default();
    for mailbox in inbox_mailboxes(root) {
        for file in emlx_files(&mailbox.path) {
            if report.files >= MAX_SYNC_FILES {
                break;
            }
            report.files += 1;
            let path_text = file.to_string_lossy().to_string();
            let mtime = file_mtime(&file);
            if known.get(&path_text) == Some(&mtime) {
                report.skipped_unchanged += 1;
                continue;
            }
            let bytes = match read_bounded(&file, MAX_EMLX_BYTES) {
                Ok(bytes) => bytes,
                Err(e) => {
                    debug!(path = %path_text, error = %e, "could not read email file");
                    report.errors += 1;
                    continue;
                }
            };
            let parsed = match parse_emlx(&bytes) {
                Ok(parsed) => parsed,
                Err(e) => {
                    debug!(path = %path_text, error = %e, "skipping unparseable email");
                    report.errors += 1;
                    continue;
                }
            };
            let relative = file
                .strip_prefix(root)
                .unwrap_or(&file)
                .to_string_lossy()
                .to_string();
            let id = email_stable_id(&mailbox.account, parsed.message_id.as_deref(), &relative);
            // A second local copy of the same message (same Message-ID, another
            // file) is skipped so one email is indexed once and does not churn.
            if let Some(existing) = ledger.email(&id).await?
                && existing.source_path != path_text
            {
                report.skipped_unchanged += 1;
                continue;
            }
            report.parsed += 1;
            let received_at = parsed.date.or_else(|| mtime_datetime(mtime)).unwrap_or(now);
            let record = mimir_agency::EmailRecord {
                id,
                account: mailbox.account.clone(),
                folder: mailbox.folder.clone(),
                source_path: path_text,
                source_mtime: mtime,
                message_id: parsed.message_id,
                subject: truncate_chars(&parsed.subject, MAX_SUBJECT_CHARS),
                from_name: parsed.from_name,
                from_email: truncate_chars(&parsed.from_email, MAX_ADDRESS_CHARS),
                to_addrs: if parsed.to.trim().is_empty() {
                    None
                } else {
                    Some(truncate_chars(&parsed.to, MAX_ADDRESS_CHARS))
                },
                received_at,
                snippet: snippet(&parsed.body_text, LEDGER_SNIPPET_CHARS),
                ingested_at: now,
                notified_at: None,
            };
            if ledger.upsert_email(&record).await? {
                report.new += 1;
            } else {
                report.updated += 1;
            }
        }
    }
    Ok(report)
}

/// Search filters for [`search_mail_store`].
#[derive(Debug, Clone, Default)]
pub struct MailSearchQuery {
    /// Full-text terms (all must appear in subject, sender, or body).
    pub query: Option<String>,
    /// Substring filter on the sender name/address.
    pub from: Option<String>,
    /// Substring filter on the subject.
    pub subject: Option<String>,
    /// Only emails received at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Only emails received at or before this time.
    pub until: Option<DateTime<Utc>>,
    /// Maximum hits to return (clamped to 1..=50).
    pub limit: usize,
}

/// One search hit from the local mail store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailSearchHit {
    /// Stable email id.
    pub email_id: String,
    /// Account label.
    pub account: String,
    /// Mailbox path (e.g. `Inbox`, `[Gmail]/All Mail`).
    pub folder: String,
    /// Subject line.
    pub subject: String,
    /// Sender display (`Name <email>` or just email).
    pub from: String,
    /// When the message was sent/received.
    pub received_at: DateTime<Utc>,
    /// Preview around the query match (or the body start).
    pub snippet: String,
    /// Local source file.
    pub path: String,
}

struct FoundMail {
    account: String,
    folder: String,
    path: PathBuf,
}

/// Walk all non-skipped mailboxes under the root and return their emails.
fn received_mail_files(root: &Path) -> Vec<FoundMail> {
    let mut found = Vec::new();
    for version_dir in version_dirs(root) {
        let Ok(entries) = std::fs::read_dir(&version_dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let account_dir = entry.path();
            if !account_dir.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "MailData" {
                continue;
            }
            let account = account_label(&name, &top_level_names(&account_dir));
            let mut folders = Vec::new();
            collect_mailboxes(&account_dir, &mut folders, &account, &mut found);
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

fn collect_mailboxes(
    dir: &Path,
    folder_path: &mut Vec<String>,
    account: &str,
    out: &mut Vec<FoundMail>,
) {
    if out.len() >= MAX_SEARCH_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<_> = entries.filter_map(Result::ok).collect();
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if let Some(label) = name.strip_suffix(".mbox") {
                if SKIPPED_FOLDERS.contains(&label.to_ascii_lowercase().as_str()) {
                    continue;
                }
                folder_path.push(label.to_string());
                collect_mailboxes(&path, folder_path, account, out);
                folder_path.pop();
            } else {
                collect_mailboxes(&path, folder_path, account, out);
            }
        } else if name.ends_with(".emlx") && !folder_path.is_empty() && out.len() < MAX_SEARCH_FILES
        {
            out.push(FoundMail {
                account: account.to_string(),
                folder: folder_path.join("/"),
                path,
            });
        }
    }
}

/// Search received mail in the local store, newest matches first.
pub fn search_mail_store(root: &Path, query: &MailSearchQuery) -> Vec<MailSearchHit> {
    let terms: Vec<String> = query
        .query
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|term| !term.is_empty())
        .collect();
    let from_filter = query
        .from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let subject_filter = query
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let limit = query.limit.clamp(1, 50);
    let mut hits: Vec<MailSearchHit> = Vec::new();
    let mut bytes_read: u64 = 0;
    for mail in received_mail_files(root) {
        if bytes_read >= MAX_SEARCH_BYTES {
            break;
        }
        let Ok(bytes) = read_bounded(&mail.path, MAX_EMLX_BYTES) else {
            continue;
        };
        bytes_read = bytes_read.saturating_add(bytes.len() as u64);
        let Ok(parsed) = parse_emlx(&bytes) else {
            continue;
        };
        let from = match &parsed.from_name {
            Some(name) if !name.trim().is_empty() => format!("{name} <{}>", parsed.from_email),
            _ => parsed.from_email.clone(),
        };
        if let Some(filter) = &from_filter
            && !from.to_lowercase().contains(filter)
        {
            continue;
        }
        if let Some(filter) = &subject_filter
            && !parsed.subject.to_lowercase().contains(filter)
        {
            continue;
        }
        let received_at = parsed
            .date
            .or_else(|| mtime_datetime(file_mtime(&mail.path)))
            .unwrap_or_else(Utc::now);
        if let Some(since) = query.since
            && received_at < since
        {
            continue;
        }
        if let Some(until) = query.until
            && received_at > until
        {
            continue;
        }
        let body_lower = parsed.body_text.to_lowercase();
        if !terms.is_empty() {
            let subject_lower = parsed.subject.to_lowercase();
            let from_lower = from.to_lowercase();
            let matches_all = terms.iter().all(|term| {
                subject_lower.contains(term)
                    || from_lower.contains(term)
                    || body_lower.contains(term)
            });
            if !matches_all {
                continue;
            }
        }
        let relative = mail
            .path
            .strip_prefix(root)
            .unwrap_or(&mail.path)
            .to_string_lossy()
            .to_string();
        hits.push(MailSearchHit {
            email_id: email_stable_id(&mail.account, parsed.message_id.as_deref(), &relative),
            account: mail.account,
            folder: mail.folder,
            subject: parsed.subject,
            from,
            received_at,
            snippet: match_centered_snippet(&parsed.body_text, &body_lower, &terms, 240),
            path: mail.path.to_string_lossy().to_string(),
        });
    }
    hits.sort_by_key(|hit| (std::cmp::Reverse(hit.received_at), hit.path.clone()));
    let mut seen = std::collections::BTreeSet::new();
    hits.retain(|hit| seen.insert(hit.email_id.clone()));
    hits.truncate(limit);
    hits
}

/// A compact preview around the first query term in the body (falling back
/// to the start of the body).
fn match_centered_snippet(
    body: &str,
    body_lower: &str,
    terms: &[String],
    max_chars: usize,
) -> String {
    let first_pos = terms.iter().filter_map(|term| body_lower.find(term)).min();
    let Some(byte_pos) = first_pos else {
        return snippet(body, max_chars);
    };
    // Map the byte offset to a character offset.
    let char_pos = body_lower[..byte_pos].chars().count();
    let total = body.chars().count();
    let start = char_pos.saturating_sub(max_chars / 4);
    let window: String = body.chars().skip(start).take(max_chars).collect();
    let collapsed = snippet(&window, max_chars);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&collapsed);
    if start + max_chars < total {
        if out.ends_with('…') {
            out.pop();
        }
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn write_emlx(path: &Path, raw: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = format!("{}\n{}", raw.len(), raw);
        std::fs::write(path, content).unwrap();
    }

    fn raw_email(from: &str, subject: &str, date: &DateTime<Utc>, body: &str) -> String {
        format!(
            "From: {from}\r\nTo: me@example.com\r\nSubject: {subject}\r\nDate: {}\r\nMessage-Id: <msg-{}-{}@example.com>\r\n\r\n{body}\r\n",
            date.to_rfc2822(),
            subject
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>(),
            date.timestamp()
        )
    }

    fn fixture_store() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let account = dir.path().join("V10").join("11111111-AAAA");
        // A folder that makes the account-label heuristic say "outlook".
        std::fs::create_dir_all(account.join("Sync Issues.mbox")).unwrap();
        let now = Utc::now();
        let ticket_email = raw_email(
            "Ticketmaster <news@ticketmaster.com>",
            "Tickets go on sale Friday",
            &(now - TimeDelta::minutes(10)),
            "Tickets for the concert go on sale Friday at 9am.",
        );
        write_emlx(
            &account.join("Inbox.mbox/abc/Data/Messages/1.emlx"),
            &ticket_email,
        );
        // A duplicate local copy (same Message-ID) must not be indexed twice.
        write_emlx(
            &account.join("Inbox.mbox/abc/Data/Messages/1-copy.emlx"),
            &ticket_email,
        );
        write_emlx(
            &account.join("Inbox.mbox/abc/Data/Messages/2.emlx"),
            &raw_email(
                "Visa Office <visa@example.gov>",
                "Your visa application",
                &(now - TimeDelta::days(30)),
                "Your visa has been approved and the passport is ready.",
            ),
        );
        // Sent mail must not be indexed or searched.
        write_emlx(
            &account.join("Sent Items.mbox/abc/Data/Messages/3.emlx"),
            &raw_email(
                "Me <me@example.com>",
                "Re: visa application",
                &(now - TimeDelta::days(29)),
                "Thanks, visa question answered.",
            ),
        );
        // Archived mail is searchable but not an inbox trigger source.
        write_emlx(
            &account.join("Archive.mbox/abc/Data/Messages/4.emlx"),
            &raw_email(
                "Visa Office <visa@example.gov>",
                "Visa appointment booked",
                &(now - TimeDelta::days(60)),
                "Your visa appointment is booked for Monday.",
            ),
        );
        dir
    }

    #[tokio::test]
    async fn sync_indexes_inbox_mail_and_skips_unchanged_files() {
        let dir = fixture_store();
        let ledger = Ledger::open_in_memory().await.unwrap();
        let now = Utc::now();
        let report = sync_mail_store(dir.path(), &ledger, now).await.unwrap();
        assert_eq!(report.files, 3);
        assert_eq!(report.new, 2);
        assert_eq!(report.errors, 0);
        assert_eq!(report.skipped_unchanged, 1, "duplicate copy is skipped");

        let emails = ledger.emails(10).await.unwrap();
        assert_eq!(emails.len(), 2);
        let newest = &emails[0];
        assert_eq!(newest.account, "outlook");
        assert_eq!(newest.folder, "Inbox");
        assert_eq!(newest.subject, "Tickets go on sale Friday");
        assert_eq!(newest.from_email, "news@ticketmaster.com");
        assert_eq!(newest.from_name.as_deref(), Some("Ticketmaster"));
        assert!(newest.snippet.contains("go on sale Friday"));
        assert!(newest.id.starts_with("email:outlook:mid:msg-"));
        assert!(newest.notified_at.is_none());
        assert!(
            emails
                .iter()
                .all(|email| !email.subject.contains("Re: visa"))
        );

        // Second pass: unchanged and duplicate files are not re-parsed.
        let report = sync_mail_store(dir.path(), &ledger, now).await.unwrap();
        assert_eq!(report.skipped_unchanged, 3);
        assert_eq!(report.new, 0);
        assert_eq!(report.updated, 0);
        assert_eq!(report.parsed, 0);
    }

    #[test]
    fn search_scans_received_folders_and_filters() {
        let dir = fixture_store();
        let all = search_mail_store(
            dir.path(),
            &MailSearchQuery {
                query: Some("visa".into()),
                limit: 10,
                ..MailSearchQuery::default()
            },
        );
        assert_eq!(all.len(), 2, "inbox + archive, not sent: {all:?}");
        assert!(all[0].received_at > all[1].received_at);
        assert!(all[0].subject.contains("visa application"));
        assert!(all[0].snippet.to_lowercase().contains("visa"));

        // Sender + subject filters.
        let by_subject = search_mail_store(
            dir.path(),
            &MailSearchQuery {
                subject: Some("APPOINTMENT".into()),
                limit: 10,
                ..MailSearchQuery::default()
            },
        );
        assert_eq!(by_subject.len(), 1);
        assert_eq!(by_subject[0].folder, "Archive");
        assert_eq!(by_subject[0].from, "Visa Office <visa@example.gov>");

        let by_from = search_mail_store(
            dir.path(),
            &MailSearchQuery {
                from: Some("ticketmaster".into()),
                limit: 10,
                ..MailSearchQuery::default()
            },
        );
        assert_eq!(by_from.len(), 1);
        assert_eq!(by_from[0].subject, "Tickets go on sale Friday");

        // Date window and limit.
        let recent = search_mail_store(
            dir.path(),
            &MailSearchQuery {
                since: Some(Utc::now() - TimeDelta::days(7)),
                limit: 10,
                ..MailSearchQuery::default()
            },
        );
        assert_eq!(recent.len(), 1);
        let limited = search_mail_store(
            dir.path(),
            &MailSearchQuery {
                query: Some("visa".into()),
                limit: 1,
                ..MailSearchQuery::default()
            },
        );
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn account_labels_follow_mailbox_heuristics() {
        assert_eq!(
            account_label("UUID", &["[Gmail].mbox".into(), "INBOX.mbox".into()]),
            "gmail"
        );
        assert_eq!(
            account_label("UUID", &["Sync Issues.mbox".into(), "Inbox.mbox".into()]),
            "outlook"
        );
        assert_eq!(
            account_label("12345678-AAAA", &["Inbox.mbox".into()]),
            "account-12345678"
        );
    }
}
