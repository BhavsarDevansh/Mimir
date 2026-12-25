//! Slice 0 end-to-end test: the real `mimir` binary, a temp config, a
//! wiremock Hindsight + LLM backend, and the flight-preparation journey:
//!
//!   calendar import -> retain doc + typed event -> scheduler emits
//!   event.upcoming -> rule gathers evidence -> agent run -> inbox suggestion
//!   -> approve -> feedback retained.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use wiremock::matchers::{body_string_contains, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

async fn run_mimir(config: &Path, args: &[&str]) -> Output {
    run_mimir_env(config, args, &[]).await
}

async fn run_mimir_env(config: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mimir"));
    command.arg("--config").arg(config).args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().await.expect("run mimir")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

async fn mount_backend(server: &MockServer) {
    // Hindsight: retain
    Mock::given(method("POST"))
        .and(path("/v1/default/banks/devansh/memories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "bank_id": "devansh",
            "items_count": 1,
            "async": true,
            "operation_id": "op-retain"
        })))
        .mount(server)
        .await;

    // Hindsight: recall
    Mock::given(method("POST"))
        .and(path("/v1/default/banks/devansh/memories/recall"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                {
                    "id": "mem-1",
                    "text": "User prefers aisle seats on flights and arrives early at airports",
                    "type": "observation",
                    "tags": ["dom:travel"],
                    "document_id": "mimir:test:travel",
                    "scores": { "final": 0.9 }
                },
                {
                    "id": "mem-2",
                    "text": "User is flying NZ123 to Wellington this weekend",
                    "type": "world",
                    "tags": ["dom:travel"],
                    "document_id": "mimir:test:flight",
                    "scores": { "final": 0.8 }
                }
            ]
        })))
        .mount(server)
        .await;

    // Hindsight: no preference mental model yet
    Mock::given(method("GET"))
        .and(path("/v1/default/banks/devansh/mental-models/preferences"))
        .respond_with(ResponseTemplate::new(404))
        .mount(server)
        .await;

    // LLM: the agent answers directly (no tool calls needed)
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Bring a raincoat and arrive early — you prefer aisle seats and extra time at the airport."
                }
            }]
        })))
        .mount(server)
        .await;
}

fn write_config(dir: &TempDir, server_uri: &str, port: u16) -> std::path::PathBuf {
    write_config_with(dir, server_uri, port, "")
}

fn write_config_with(
    dir: &TempDir,
    server_uri: &str,
    port: u16,
    daemon_extra: &str,
) -> std::path::PathBuf {
    let config_path = dir.path().join("config.toml");
    let data_dir = dir.path().join("data");
    let rules_dir = dir.path().join("rules");
    let toml = format!(
        r#"
[llm]
base_url = "{server_uri}"
api_key = "test-key"
model = "test-model"
max_tokens = 256
timeout_secs = 10

[memory]
hindsight_url = "{server_uri}"
bank = "devansh"
timeout_secs = 10

[agent]
max_rounds = 3
max_seconds = 30

[daemon]
listen = "127.0.0.1:{port}"
calendar_lookahead_hours = 24
scheduler_interval_secs = 1
notifications = "log"
{daemon_extra}

[paths]
data_dir = "{}"
rules_dir = "{}"
"#,
        data_dir.display(),
        rules_dir.display()
    );
    std::fs::write(&config_path, toml).unwrap();
    config_path
}

fn write_ics(dir: &TempDir) -> std::path::PathBuf {
    let start = Utc::now() + ChronoDuration::hours(4);
    let ics = format!(
        "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
BEGIN:VEVENT\r\n\
UID:slice0-e2e-flight\r\n\
SUMMARY:Flight NZ123 to Wellington\r\n\
DTSTART:{}\r\n\
DTEND:{}\r\n\
LOCATION:Auckland Airport\r\n\
DESCRIPTION:Check in online\r\n\
STATUS:CONFIRMED\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n",
        start.format("%Y%m%dT%H%M%SZ"),
        (start + ChronoDuration::hours(1)).format("%Y%m%dT%H%M%SZ"),
    );
    let path = dir.path().join("flight.ics");
    std::fs::write(&path, ics).unwrap();
    path
}

async fn json_output(output: &Output) -> Value {
    serde_json::from_str(&stdout(output)).unwrap_or_else(|e| {
        panic!(
            "stdout was not JSON ({e}): stdout=`{}` stderr=`{}`",
            stdout(output),
            stderr(output)
        )
    })
}

async fn flow(config: &Path, ics: &Path, server: &MockServer) -> anyhow::Result<()> {
    // 1. init writes the example rule (config exists, so it is kept).
    let out = run_mimir(config, &["init"]).await;
    assert!(out.status.success(), "init failed: {}", stderr(&out));
    assert!(
        stdout(&out).contains("flight_prep.toml"),
        "{}",
        stdout(&out)
    );

    // 2. rules list shows the example rule.
    let out = run_mimir(config, &["rules", "list"]).await;
    assert!(out.status.success(), "rules list failed: {}", stderr(&out));
    assert!(stdout(&out).contains("flight.prep"), "{}", stdout(&out));

    // 3. calendar parse works without the daemon.
    let out = run_mimir(config, &["calendar", "parse", ics.to_str().unwrap()]).await;
    assert!(
        out.status.success(),
        "calendar parse failed: {}",
        stderr(&out)
    );
    assert!(stdout(&out).contains("Flight NZ123 to Wellington"));

    // 4. start the daemon.
    let out = run_mimir(config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    assert!(stdout(&out).contains("started"), "{}", stdout(&out));

    let out = run_mimir(config, &["status", "--json"]).await;
    let status = json_output(&out).await;
    assert_eq!(status["status"], "ok");
    assert_eq!(status["rules"], 2);

    // 5. import the calendar file (retains the document and stores the event).
    let out = run_mimir(config, &["calendar", "import", ics.to_str().unwrap()]).await;
    assert!(out.status.success(), "import failed: {}", stderr(&out));
    assert!(
        stdout(&out).contains("Imported 1 event(s)"),
        "{}",
        stdout(&out)
    );

    // 6. wait for the scheduler to emit event.upcoming and the engine to
    //    draft the suggestion into the inbox.
    let mut approval: Option<Value> = None;
    for _ in 0..100 {
        let out = run_mimir(config, &["inbox", "--json"]).await;
        if out.status.success() {
            let value = json_output(&out).await;
            if let Some(items) = value.as_array() {
                if let Some(first) = items.first() {
                    approval = Some(first.clone());
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let approval = approval.expect("suggestion should reach the inbox");
    assert_eq!(
        approval["title"],
        "Upcoming flight: Flight NZ123 to Wellington"
    );
    let body = approval["body"].as_str().unwrap_or_default();
    assert!(body.contains("raincoat"), "unexpected body: {body}");
    let id = approval["id"].as_str().unwrap().to_string();
    assert_eq!(approval["rule_name"], "flight.prep");

    // 7. approve it: delivered (logged) + acceptance feedback retained.
    let out = run_mimir(config, &["approve", &id, "--json"]).await;
    assert!(out.status.success(), "approve failed: {}", stderr(&out));
    let decided = json_output(&out).await;
    assert_eq!(decided["status"], "executed");

    // 8. audit: the decision log carries the evidence ids.
    let out = run_mimir(config, &["decisions", "--json"]).await;
    let decisions = json_output(&out).await;
    let first = &decisions[0];
    assert_eq!(first["outcome"], "suggested");
    assert!(!first["evidence"].as_array().unwrap().is_empty());

    // 8b. rule stats show the decision and the accepted approval.
    let out = run_mimir(config, &["rules", "stats", "--json"]).await;
    assert!(out.status.success(), "rules stats failed: {}", stderr(&out));
    let stats = json_output(&out).await;
    let flight_stats = stats
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["rule"] == "flight.prep")
        .expect("flight.prep stats row");
    assert_eq!(flight_stats["decisions"]["suggested"], 1);
    assert_eq!(flight_stats["approvals"]["executed"], 1);
    assert_eq!(flight_stats["signals"]["acceptance_streak"], 1);
    assert_eq!(flight_stats["signals"]["rejection_streak"], 0);

    // 9. events list has the imported event.
    let out = run_mimir(config, &["events", "--json"]).await;
    let events = json_output(&out).await;
    assert_eq!(events.as_array().unwrap().len(), 1);
    assert_eq!(events[0]["title"], "Flight NZ123 to Wellington");

    // 10. Hindsight saw at least two retains: the event document and the
    //     approval feedback document.
    let requests = server.received_requests().await.unwrap_or_default();
    let retain_count = requests
        .iter()
        .filter(|r| r.url.path() == "/v1/default/banks/devansh/memories")
        .count();
    assert!(
        retain_count >= 2,
        "expected event retain + feedback retain, saw {retain_count}"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn slice0_flight_journey_end_to_end() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);
    let ics = write_ics(&dir);

    let result = flow(&config, &ics, &server).await;

    // Always attempt to stop the daemon so a failed assertion cannot leave it
    // running.
    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
    assert!(stdout(&stop).contains("stopped"), "{}", stdout(&stop));

    result.unwrap();

    // After stop, status reports the daemon as not running.
    let out = run_mimir(&config, &["status", "--json"]).await;
    let status = json_output(&out).await;
    assert_eq!(status["status"], "stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_memory_commands_talk_to_hindsight() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let out = run_mimir(
        &config,
        &[
            "memory",
            "remember",
            "User prefers aisle seats on flights",
            "--tags",
            "dom:travel",
            "--document-id",
            "mimir:test:cli-memory",
            "--context",
            "test fact",
        ],
    )
    .await;
    assert!(out.status.success(), "remember failed: {}", stderr(&out));
    assert!(
        stdout(&out).contains("mimir:test:cli-memory"),
        "{}",
        stdout(&out)
    );

    let out = run_mimir(
        &config,
        &[
            "memory",
            "recall",
            "seat preference",
            "--tags",
            "dom:travel",
            "--json",
        ],
    )
    .await;
    assert!(out.status.success(), "recall failed: {}", stderr(&out));
    let recalled = json_output(&out).await;
    let items = recalled.as_array().expect("recall JSON array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], "mem-1");
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_memory_forget_deletes_a_document() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(
            "/v1/default/banks/devansh/documents/mimir:test:to-forget",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(&dir, &server.uri(), free_port());

    let out = run_mimir(
        &config,
        &["memory", "forget", "mimir:test:to-forget", "--json"],
    )
    .await;
    assert!(out.status.success(), "forget failed: {}", stderr(&out));
    let body = json_output(&out).await;
    assert_eq!(body["forgot"], "mimir:test:to-forget");
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_cli_run_and_chat_use_the_mock_llm() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    // One-shot run.
    let out = run_mimir(&config, &["run", "What should I pack?", "--verbose"]).await;
    assert!(out.status.success(), "run failed: {}", stderr(&out));
    assert!(stdout(&out).contains("raincoat"), "{}", stdout(&out));
    assert!(stderr(&out).contains("rounds: 1"), "{}", stderr(&out));

    // Chat over piped stdin.
    let mut child = Command::new(env!("CARGO_BIN_EXE_mimir"))
        .arg("--config")
        .arg(&config)
        .arg("chat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mimir chat");
    {
        let mut stdin = child.stdin.take().expect("chat stdin");
        stdin.write_all(b"hello there\nexit\n").await.unwrap();
    }
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "chat failed: {}", stderr(&output));
    let chat_stdout = stdout(&output);
    assert!(chat_stdout.contains("Mimir chat"), "{chat_stdout}");
    assert!(chat_stdout.contains("raincoat"), "{chat_stdout}");

    // Chat does not retain turns unless `--remember` is passed: a chat turn is
    // conversation, not a durable fact about the user.
    let retains = server
        .received_requests()
        .await
        .expect("requests")
        .iter()
        .filter(|r| {
            r.method.as_str() == "POST" && r.url.path() == "/v1/default/banks/devansh/memories"
        })
        .count();
    assert_eq!(retains, 0, "chat retained a turn without --remember");
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_remembers_each_turn_as_its_own_document() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let mut child = Command::new(env!("CARGO_BIN_EXE_mimir"))
        .arg("--config")
        .arg(&config)
        .args(["chat", "--remember"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mimir chat");
    {
        let mut stdin = child.stdin.take().expect("chat stdin");
        stdin
            .write_all(b"hello there\nwhat about now?\nexit\n")
            .await
            .unwrap();
    }
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "chat failed: {}", stderr(&output));
    assert!(
        !stderr(&output).contains("could not retain"),
        "chat retain warned: {}",
        stderr(&output)
    );

    let requests = server.received_requests().await.expect("requests");
    let retains: Vec<Value> = requests
        .iter()
        .filter(|r| r.url.path() == "/v1/default/banks/devansh/memories")
        .map(|r| serde_json::from_slice::<Value>(&r.body).expect("retain body"))
        .collect();
    assert_eq!(retains.len(), 2, "one retain per turn: {retains:?}");
    let mut ids = Vec::new();
    for body in &retains {
        let items = body["items"].as_array().expect("items");
        assert_eq!(items.len(), 1, "one item per turn: {body}");
        ids.push(items[0]["document_id"].as_str().unwrap().to_string());
    }
    assert_ne!(ids[0], ids[1], "document ids must differ per turn: {ids:?}");
    assert!(
        ids.iter().all(|id| id.starts_with("mimir:chat:")),
        "{ids:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hooks_cli_manages_hindsight_webhooks() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/default/banks/devansh/webhooks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "wh-1",
            "bank_id": "devansh",
            "url": "http://127.0.0.1:7777/hooks/hindsight",
            "event_types": ["retain.completed", "consolidation.completed", "memory_defense.triggered"],
            "enabled": true
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/default/banks/devansh/webhooks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{
                "id": "wh-1",
                "url": "http://127.0.0.1:7777/hooks/hindsight",
                "event_types": ["retain.completed"],
                "enabled": true
            }],
            "total": 1,
            "limit": 100,
            "offset": 0
        })))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v1/default/banks/devansh/webhooks/wh-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config_with(&dir, &server.uri(), port, "webhook_secret = \"s3cret\"");

    // register
    let out = run_mimir(&config, &["hooks", "register", "--json"]).await;
    assert!(
        out.status.success(),
        "hooks register failed: {}",
        stderr(&out)
    );
    let registration = json_output(&out).await;
    assert_eq!(registration["id"], "wh-1");
    let requests = server.received_requests().await.unwrap_or_default();
    let register_body = requests
        .iter()
        .find(|r| {
            r.method.as_str() == "POST" && r.url.path() == "/v1/default/banks/devansh/webhooks"
        })
        .expect("register POST was sent");
    let body: Value = serde_json::from_slice(&register_body.body).unwrap();
    assert_eq!(
        body["url"],
        format!("http://127.0.0.1:{port}/hooks/hindsight")
    );
    assert_eq!(body["secret"], "s3cret");
    assert_eq!(body["event_types"].as_array().unwrap().len(), 3);

    // list
    let out = run_mimir(&config, &["hooks", "list"]).await;
    assert!(out.status.success(), "hooks list failed: {}", stderr(&out));
    assert!(stdout(&out).contains("wh-1"));

    // remove
    let out = run_mimir(&config, &["hooks", "remove", "wh-1"]).await;
    assert!(
        out.status.success(),
        "hooks remove failed: {}",
        stderr(&out)
    );
    assert!(stdout(&out).contains("Removed webhook wh-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn hooks_register_requires_a_secret() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(&dir, &server.uri(), free_port());
    let out = run_mimir(&config, &["hooks", "register"]).await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("no webhook secret"),
        "{}",
        stderr(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_reports_all_checks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "healthy"})))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(&dir, &server.uri(), free_port());
    let out = run_mimir(&config, &["doctor", "--json"]).await;
    assert!(out.status.success(), "doctor failed: {}", stderr(&out));
    let checks = json_output(&out).await;
    let checks = checks.as_array().expect("doctor JSON array");
    let names: Vec<&str> = checks
        .iter()
        .map(|c| c["check"].as_str().unwrap_or_default())
        .collect();
    assert!(names.contains(&"config"));
    assert!(names.contains(&"rules"));
    assert!(names.contains(&"hindsight"));
    assert!(names.contains(&"llm"));
    assert!(names.contains(&"daemon"));
    for check in checks {
        assert_eq!(check["ok"], true, "check failed: {check}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_fails_when_hindsight_is_unhealthy() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(503).set_body_string("database down"))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(&dir, &server.uri(), free_port());
    let out = run_mimir(&config, &["doctor"]).await;
    assert!(!out.status.success());
    assert!(
        stdout(&out).contains("[fail] hindsight"),
        "{}",
        stdout(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn caldav_sync_imports_incrementally_using_a_stored_cursor() {
    let server = MockServer::start().await;
    mount_backend(&server).await;

    let full_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/cal/e1.ics</d:href>
    <d:propstat><d:prop><d:getetag>"etag-1"</d:getetag>
    <cal:calendar-data>BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:e1@example.com
SUMMARY:Flight NZ123 to Wellington
DTSTART:20261225T090000Z
LOCATION:Auckland Airport
END:VEVENT
END:VCALENDAR</cal:calendar-data>
    </d:prop></d:propstat>
  </d:response>
  <d:sync-token>tok-1</d:sync-token>
</d:multistatus>"#;
    Mock::given(method("REPORT"))
        .and(path("/cal/"))
        .and(body_string_contains("<d:sync-token/>"))
        .respond_with(ResponseTemplate::new(207).set_body_string(full_body))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path("/cal/"))
        .and(body_string_contains("<d:sync-token>tok-1</d:sync-token>"))
        .respond_with(ResponseTemplate::new(207).set_body_string(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <d:sync-token>tok-2</d:sync-token>
</d:multistatus>"#,
        ))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);
    let caldav_url = format!("{}/cal/", server.uri());

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    let sync_args = [
        "calendar",
        "sync",
        "--url",
        &caldav_url,
        "--username",
        "me@example.com",
        "--password-env",
        "CAL_TEST_PW",
        "--account",
        "personal",
    ];
    let first = run_mimir_env(&config, &sync_args, &[("CAL_TEST_PW", "app-password")]).await;
    assert!(first.status.success(), "sync failed: {}", stderr(&first));
    assert!(
        stdout(&first).contains("imported 1 event(s)"),
        "{}",
        stdout(&first)
    );

    let out = run_mimir(&config, &["events", "--json"]).await;
    let events = json_output(&out).await;
    assert_eq!(events.as_array().unwrap().len(), 1);
    assert_eq!(events[0]["title"], "Flight NZ123 to Wellington");
    assert_eq!(events[0]["account"], "personal");
    assert_eq!(events[0]["id"], "calendar:personal:e1@example.com");

    // Second sync sends the stored cursor and imports nothing new.
    let second = run_mimir_env(&config, &sync_args, &[("CAL_TEST_PW", "app-password")]).await;
    assert!(
        second.status.success(),
        "second sync failed: {}",
        stderr(&second)
    );
    assert!(
        stdout(&second).contains("Synced 0 changed resource(s): imported 0 event(s)"),
        "{}",
        stdout(&second)
    );

    // A missing password env var is a clear error.
    let missing = run_mimir(&config, &sync_args).await;
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("CAL_TEST_PW"),
        "{}",
        stderr(&missing)
    );

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn caldav_sync_propagates_server_deletions() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    Mock::given(method("DELETE"))
        .and(path_regex(
            r"^/v1/default/banks/devansh/documents/mimir:calendar:personal:e1%40example\.com$",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
        .expect(1)
        .mount(&server)
        .await;

    let changed_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/cal/e1.ics</d:href>
    <d:propstat><d:prop><d:getetag>"etag-1"</d:getetag>
    <cal:calendar-data>BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:e1@example.com
SUMMARY:Flight NZ123 to Wellington
DTSTART:20261225T090000Z
LOCATION:Auckland Airport
END:VEVENT
END:VCALENDAR</cal:calendar-data>
    </d:prop></d:propstat>
  </d:response>
  <d:sync-token>tok-1</d:sync-token>
</d:multistatus>"#;
    Mock::given(method("REPORT"))
        .and(path("/cal/"))
        .and(body_string_contains("<d:sync-token/>"))
        .respond_with(ResponseTemplate::new(207).set_body_string(changed_body))
        .expect(1)
        .mount(&server)
        .await;

    let deleted_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/cal/e1.ics</d:href>
    <d:status>HTTP/1.1 404 Not Found</d:status>
  </d:response>
  <d:sync-token>tok-2</d:sync-token>
</d:multistatus>"#;
    Mock::given(method("REPORT"))
        .and(path("/cal/"))
        .and(body_string_contains("<d:sync-token>tok-1</d:sync-token>"))
        .respond_with(ResponseTemplate::new(207).set_body_string(deleted_body))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);
    let caldav_url = format!("{}/cal/", server.uri());
    let sync_args = [
        "calendar",
        "sync",
        "--url",
        &caldav_url,
        "--username",
        "me@example.com",
        "--password-env",
        "CAL_TEST_PW",
        "--account",
        "personal",
    ];

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    let first = run_mimir_env(&config, &sync_args, &[("CAL_TEST_PW", "app-password")]).await;
    assert!(first.status.success(), "sync failed: {}", stderr(&first));
    let events_out = run_mimir(&config, &["events", "--json"]).await;
    let events = json_output(&events_out).await;
    assert_eq!(events.as_array().unwrap().len(), 1);

    let second = run_mimir_env(&config, &sync_args, &[("CAL_TEST_PW", "app-password")]).await;
    assert!(second.status.success(), "sync failed: {}", stderr(&second));
    assert!(
        stdout(&second).contains("removed 1 event(s)"),
        "{}",
        stdout(&second)
    );
    let events_out = run_mimir(&config, &["events", "--json"]).await;
    let events = json_output(&events_out).await;
    assert!(
        events.as_array().unwrap().is_empty(),
        "deleted event should be gone: {events}"
    );

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn timer_rule_fires_once_per_slot() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("timer_ping.toml"),
        r#"
name = "timer.ping"
[trigger]
kind = "timer"
schedule = "every 1h"
[policy]
mode = "notify"
[action]
type = "notify"
title = "Timer tick"
body = "Fired at {{time}} on {{date}}"
"#,
    )
    .unwrap();

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    // The first scheduler tick fires the timer rule immediately and records a
    // notified decision.
    let mut fired = false;
    for _ in 0..50 {
        let out = run_mimir(&config, &["decisions", "--json"]).await;
        if out.status.success() {
            let decisions = json_output(&out).await;
            if decisions.as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|d| d["rule_name"] == "timer.ping" && d["outcome"] == "notified")
            }) {
                fired = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(fired, "timer rule should fire on the first scheduler tick");

    // Further ticks inside the same hour slot are deduped by the trigger key.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let out = run_mimir(&config, &["decisions", "--json"]).await;
    let decisions = json_output(&out).await;
    let count = decisions
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["rule_name"] == "timer.ping")
        .count();
    assert_eq!(count, 1, "one decision per timer slot: {decisions}");

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn recurring_calendar_event_import_fires_once_per_occurrence() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("event_ping.toml"),
        r#"
name = "event.ping"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "notify"
[action]
type = "notify"
title = "Soon: {{title}}"
body = "Starts {{date}} {{time}}"
"#,
    )
    .unwrap();

    // First occurrence in two hours, repeating daily (three occurrences).
    let start = Utc::now() + ChronoDuration::hours(2);
    let ics = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:recurring-1\r\nSUMMARY:Daily check-in\r\nDTSTART:{}\r\nDTEND:{}\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        start.format("%Y%m%dT%H%M%SZ"),
        (start + ChronoDuration::minutes(30)).format("%Y%m%dT%H%M%SZ"),
    );
    let path = dir.path().join("recurring.ics");
    std::fs::write(&path, ics).unwrap();

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["calendar", "import", path.to_str().unwrap()]).await;
    assert!(out.status.success(), "import failed: {}", stderr(&out));

    // The scheduler expands the recurring event: exactly one occurrence lies
    // inside the 24-hour look-ahead window.
    let mut fired = false;
    for _ in 0..50 {
        let out = run_mimir(&config, &["decisions", "--json"]).await;
        if out.status.success() {
            let decisions = json_output(&out).await;
            if decisions.as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|d| d["rule_name"] == "event.ping" && d["outcome"] == "notified")
            }) {
                fired = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(fired, "recurring event occurrence should trigger the rule");

    // Further ticks in the same window do not duplicate that occurrence.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let out = run_mimir(&config, &["decisions", "--json"]).await;
    let decisions = json_output(&out).await;
    let count = decisions
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["rule_name"] == "event.ping")
        .count();
    assert_eq!(count, 1, "one decision per occurrence: {decisions}");

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn email_draft_rule_writes_a_draft_on_approval() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("flight_email.toml"),
        r#"
name = "flight.email"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "suggest"
[action]
type = "notify"
title = "Email for {{title}}"
body = "Draft note about {{title}}."
[deliver]
type = "email_draft"
to = "me@example.com"
"#,
    )
    .unwrap();

    let ics_path = write_ics(&dir);
    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["calendar", "import", ics_path.to_str().unwrap()]).await;
    assert!(out.status.success(), "import failed: {}", stderr(&out));

    let mut approval_id: Option<String> = None;
    for _ in 0..100 {
        let out = run_mimir(&config, &["inbox", "--json"]).await;
        if out.status.success() {
            let value = json_output(&out).await;
            if let Some(first) = value.as_array().and_then(|items| items.first()) {
                assert_eq!(first["deliver"]["type"], "email_draft");
                approval_id = first["id"].as_str().map(str::to_string);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let approval_id = approval_id.expect("email suggestion should reach the inbox");
    let out = run_mimir(&config, &["approve", &approval_id]).await;
    assert!(out.status.success(), "approve failed: {}", stderr(&out));

    let drafts_dir = dir.path().join("data").join("drafts");
    let entries: Vec<_> = std::fs::read_dir(&drafts_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "one draft file: {entries:?}");
    let content = std::fs::read_to_string(&entries[0]).unwrap();
    assert!(content.contains("To: me@example.com"), "{content}");
    assert!(
        content.contains("Subject: Email for Flight NZ123 to Wellington"),
        "{content}"
    );
    assert!(
        content.contains("Draft note about Flight NZ123 to Wellington."),
        "{content}"
    );

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn init_writes_a_webhook_secret_into_the_new_config() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let data_dir = dir.path().join("data");
    let rules_dir = dir.path().join("rules");
    let out = run_mimir_env(
        &config_path,
        &["init"],
        &[
            ("MIMIR_DATA_DIR", data_dir.to_str().unwrap()),
            ("MIMIR_RULES_DIR", rules_dir.to_str().unwrap()),
        ],
    )
    .await;
    assert!(out.status.success(), "init failed: {}", stderr(&out));
    let text = std::fs::read_to_string(&config_path).unwrap();
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    let secret = parsed["daemon"]["webhook_secret"]
        .as_str()
        .expect("webhook_secret should be written by init");
    assert!(secret.len() >= 32, "secret too short: {secret}");
    assert!(rules_dir.join("flight_prep.toml").exists());
    assert!(rules_dir.join("reminder_due.toml").exists());
    assert!(data_dir.exists());
}

#[test]
fn example_rules_parse() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/rules");
    let set = mimir_agency::RuleSet::from_dir(&dir).expect("example rules should load");
    assert_eq!(set.len(), 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_test_previews_a_rule_without_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(&dir, "http://127.0.0.1:9", free_port());
    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("timer_ping.toml"),
        r#"
name = "timer.ping"
[trigger]
kind = "timer"
schedule = "08:00"
[policy]
mode = "notify"
[action]
type = "notify"
title = "Ping {{date}}"
body = "At {{time}}"
"#,
    )
    .unwrap();
    std::fs::write(
        rules_dir.join("event_ping.toml"),
        r#"
name = "event.ping"
[trigger]
kind = "event_upcoming"
within = "24h"
[policy]
mode = "suggest"
[action]
type = "notify"
title = "Soon: {{title}}"
body = "At {{time}}"
"#,
    )
    .unwrap();

    let out = run_mimir(&config, &["rules", "test", "timer.ping", "--json"]).await;
    assert!(out.status.success(), "rules test failed: {}", stderr(&out));
    let report = json_output(&out).await;
    assert_eq!(report["rule_name"], "timer.ping");
    assert_eq!(report["matched"], true);
    assert_eq!(report["outcome"], "would_autonomous");
    assert_eq!(report["deliver"]["type"], "notify");
    let title = report["title"].as_str().unwrap_or_default();
    assert!(title.starts_with("Ping "), "{title}");
    assert!(
        report["body"]
            .as_str()
            .unwrap_or_default()
            .starts_with("At ")
    );

    // Non-timer rules need a trigger; the error is explicit.
    let missing = run_mimir(&config, &["rules", "test", "event.ping"]).await;
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("needs a trigger"),
        "{}",
        stderr(&missing)
    );

    // With a trigger JSON the same rule previews as a suggestion.
    let trigger = json!({
        "id": "dry-run-trigger",
        "kind": "connector",
        "occurred_at": "2026-12-19T12:00:00Z",
        "dedupe_key": "dry-run:event",
        "tags": ["kind:flight"],
        "payload": {
            "type": "event_upcoming",
            "event_id": "calendar:default:uid-1",
            "title": "Flight NZ123",
            "starts_at": "2026-12-19T17:00:00Z",
            "event_kind": "flight"
        }
    });
    let trigger_path = dir.path().join("trigger.json");
    std::fs::write(&trigger_path, serde_json::to_string(&trigger).unwrap()).unwrap();
    let out = run_mimir(
        &config,
        &[
            "rules",
            "test",
            "event.ping",
            "--trigger",
            trigger_path.to_str().unwrap(),
            "--json",
        ],
    )
    .await;
    assert!(out.status.success(), "rules test failed: {}", stderr(&out));
    let report = json_output(&out).await;
    assert_eq!(report["outcome"], "would_manage");
    assert_eq!(report["title"], "Soon: Flight NZ123");
}

#[tokio::test(flavor = "multi_thread")]
async fn reload_command_loads_a_new_rule_file() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let out = run_mimir(&config, &["init"]).await;
    assert!(out.status.success(), "init failed: {}", stderr(&out));

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    // Add a second rule file and reload without restarting the daemon.
    let watch_rule = r#"
name = "memory.watch"
[trigger]
kind = "memory_changed"
tags = ["dom:travel"]
[policy]
mode = "notify"
[action]
type = "notify"
title = "New travel memory"
body = "{{summary}}"
"#;
    std::fs::write(
        dir.path().join("rules").join("memory_watch.toml"),
        watch_rule,
    )
    .unwrap();
    let out = run_mimir(&config, &["reload", "--json"]).await;
    assert!(out.status.success(), "reload failed: {}", stderr(&out));
    let body = json_output(&out).await;
    assert_eq!(body["rules"], 3);

    let out = run_mimir(&config, &["status", "--json"]).await;
    let status = json_output(&out).await;
    assert_eq!(status["rules"], 3);

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn reminders_cli_schedules_and_fires_through_the_daemon() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("reminder_due.toml"),
        r#"
name = "reminder.due"
[trigger]
kind = "reminder_due"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Reminder: {{reminder_title}}"
body = "Reminder due {{reminder_due}} UTC. {{reminder_notes}}"
"#,
    )
    .unwrap();

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    // Add a reminder that is already due (inside the creation grace window) so
    // the next scheduler tick emits reminder.due.
    let due = (Utc::now() - ChronoDuration::minutes(1)).to_rfc3339();
    let out = run_mimir(
        &config,
        &[
            "reminders",
            "add",
            "Check visa",
            "--at",
            &due,
            "--notes",
            "Bring passport",
            "--json",
        ],
    )
    .await;
    assert!(
        out.status.success(),
        "reminders add failed: {}",
        stderr(&out)
    );
    let reminder = json_output(&out).await;
    let id = reminder["id"].as_str().expect("reminder id").to_string();
    assert_eq!(reminder["status"], "pending");
    assert_eq!(reminder["source"], "cli");
    assert_eq!(reminder["notes"], "Bring passport");

    let mut fired = false;
    for _ in 0..60 {
        let out = run_mimir(&config, &["decisions", "--json"]).await;
        if out.status.success() {
            let decisions = json_output(&out).await;
            if decisions.as_array().is_some_and(|items| {
                items.iter().any(|d| {
                    d["rule_name"] == "reminder.due"
                        && d["outcome"] == "notified"
                        && d["reason"]
                            .as_str()
                            .is_some_and(|reason| reason.contains("Reminder: Check visa"))
                })
            }) {
                fired = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(fired, "due reminder should fire through the daemon");

    // The reminder is marked fired after its trigger was emitted.
    let out = run_mimir(&config, &["reminders", "list", "--json"]).await;
    assert!(
        out.status.success(),
        "reminders list failed: {}",
        stderr(&out)
    );
    let open = json_output(&out).await;
    assert_eq!(open.as_array().unwrap().len(), 1);
    assert_eq!(open[0]["id"], id.as_str());
    assert_eq!(open[0]["status"], "fired");

    // Another tick does not fire the same due time again.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let out = run_mimir(&config, &["decisions", "--json"]).await;
    let decisions = json_output(&out).await;
    let count = decisions
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["rule_name"] == "reminder.due")
        .count();
    assert_eq!(count, 1, "one decision per reminder due time: {decisions}");

    // Snoozing re-arms it at a future due time and counts the snooze.
    let out = run_mimir(&config, &["reminders", "snooze", &id, "10m", "--json"]).await;
    assert!(
        out.status.success(),
        "reminders snooze failed: {}",
        stderr(&out)
    );
    let snoozed = json_output(&out).await;
    assert_eq!(snoozed["status"], "pending");
    assert_eq!(snoozed["snooze_count"], 1);
    let new_due = chrono::DateTime::parse_from_rfc3339(snoozed["due_at"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert!(new_due > Utc::now() + ChronoDuration::minutes(8));

    let out = run_mimir(&config, &["reminders", "done", &id, "--json"]).await;
    assert!(
        out.status.success(),
        "reminders done failed: {}",
        stderr(&out)
    );
    let closed = json_output(&out).await;
    assert_eq!(closed["status"], "done");

    // No open reminders remain, but --all still shows the closed one.
    let out = run_mimir(&config, &["reminders", "list", "--json"]).await;
    let open = json_output(&out).await;
    assert!(open.as_array().unwrap().is_empty(), "{open}");
    let out = run_mimir(&config, &["reminders", "list", "--all", "--json"]).await;
    let all = json_output(&out).await;
    assert_eq!(all.as_array().unwrap().len(), 1);
    assert_eq!(all[0]["status"], "done");

    // Closing an already-closed reminder is a clear error.
    let out = run_mimir(&config, &["reminders", "cancel", &id]).await;
    assert!(!out.status.success());
    assert!(stderr(&out).contains("already done"), "{}", stderr(&out));

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_delivery_is_recorded_and_retried_from_the_outbox() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::Request;

    let server = MockServer::start().await;
    mount_backend(&server).await;

    // Home Assistant: fail the first call, accept every later one.
    let ha_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let ha_calls_for_mock = ha_calls.clone();
    Mock::given(method("POST"))
        .and(path("/api/services/notify/phone"))
        .respond_with(move |_req: &Request| {
            if ha_calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(500).set_body_string("temporarily unavailable")
            } else {
                ResponseTemplate::new(200).set_body_json(json!([{ "ok": true }]))
            }
        })
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config_with(
        &dir,
        &server.uri(),
        port,
        &format!(
            "[actions.home_assistant]\nbase_url = \"{}\"\ntoken = \"test-token\"",
            server.uri()
        ),
    );
    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("flight_ha.toml"),
        r#"
name = "flight.ha"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"
[policy]
mode = "managed"
[action]
type = "agent_run"
goal = "Draft a short phone alert for {{title}}"
max_turns = 2
[deliver]
type = "home_assistant"
service = "notify.phone"
data = { message = "{{draft_body}}" }
"#,
    )
    .unwrap();
    let ics = write_ics(&dir);

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["calendar", "import", ics.to_str().unwrap()]).await;
    assert!(out.status.success(), "import failed: {}", stderr(&out));

    let mut approval_id = None;
    for _ in 0..100 {
        let out = run_mimir(&config, &["inbox", "--json"]).await;
        if out.status.success() {
            let value = json_output(&out).await;
            if let Some(first) = value.as_array().and_then(|items| items.first()) {
                approval_id = first["id"].as_str().map(str::to_string);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let approval_id = approval_id.expect("suggestion should reach the inbox");

    // The first Home Assistant call fails: approve errors, the approval is
    // marked failed, and the delivery waits in the outbox for retry.
    let out = run_mimir(&config, &["approve", &approval_id]).await;
    assert!(
        !out.status.success(),
        "approve should fail on transport error"
    );
    assert!(stderr(&out).contains("retry scheduled"), "{}", stderr(&out));
    let out = run_mimir(&config, &["inbox", "--all", "--json"]).await;
    let approvals = json_output(&out).await;
    assert_eq!(approvals[0]["id"], approval_id.as_str());
    assert_eq!(approvals[0]["status"], "failed");

    let out = run_mimir(&config, &["outbox", "--json"]).await;
    assert!(out.status.success(), "outbox failed: {}", stderr(&out));
    let entries = json_output(&out).await;
    let entries = entries.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["status"], "pending");
    assert_eq!(entries[0]["attempts"], 1);
    assert_eq!(entries[0]["approval_id"], approval_id.as_str());
    assert_eq!(entries[0]["rule_name"], "flight.ha");
    assert!(
        entries[0]["last_error"]
            .as_str()
            .is_some_and(|e| e.contains("Home Assistant") || e.contains("500")),
        "unexpected last_error: {}",
        entries[0]["last_error"]
    );

    let out = run_mimir(&config, &["status", "--json"]).await;
    let status = json_output(&out).await;
    assert_eq!(status["outbox_pending"], 1);
    assert_eq!(status["outbox_failed"], 0);

    // Manual retry bypasses the backoff and delivers now.
    let out = run_mimir(&config, &["retry", &approval_id, "--json"]).await;
    assert!(out.status.success(), "retry failed: {}", stderr(&out));
    let retried = json_output(&out).await;
    assert_eq!(retried["status"], "executed");
    assert_eq!(ha_calls.load(Ordering::SeqCst), 2);

    let out = run_mimir(&config, &["outbox", "--all", "--json"]).await;
    let entries = json_output(&out).await;
    assert_eq!(entries[0]["status"], "delivered");
    assert_eq!(entries[0]["attempts"], 2);
    let out = run_mimir(&config, &["status", "--json"]).await;
    let status = json_output(&out).await;
    assert_eq!(status["outbox_pending"], 0);

    // A delivered approval is not retryable.
    let out = run_mimir(&config, &["retry", &approval_id]).await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("only failed deliveries can be retried"),
        "{}",
        stderr(&out)
    );

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_forget_proposal_is_inboxed_and_approval_deletes_the_document() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let server = MockServer::start().await;
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls_for_mock = llm_calls.clone();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_req: &wiremock::Request| {
            if llm_calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_1",
                                "type": "function",
                                "function": {
                                    "name": "memory_forget",
                                    "arguments": "{\"document_id\":\"mimir:test:old-fact\",\"reason\":\"The user said it is outdated\"}"
                                }
                            }]
                        }
                    }]
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "I proposed forgetting that memory — approve it in your inbox."
                        }
                    }]
                }))
            }
        })
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(
            "/v1/default/banks/devansh/documents/mimir:test:old-fact",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    // The agent does not delete directly: it queues an approval in the ledger.
    let out = run_mimir(&config, &["run", "Forget my old address"]).await;
    assert!(out.status.success(), "run failed: {}", stderr(&out));
    assert!(
        stdout(&out).contains("proposed forgetting"),
        "{}",
        stdout(&out)
    );
    assert_eq!(llm_calls.load(Ordering::SeqCst), 2);
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .all(|req| req.method != "DELETE"),
        "nothing is deleted before approval"
    );

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["inbox", "--json"]).await;
    let inbox = json_output(&out).await;
    let approval = inbox
        .as_array()
        .and_then(|items| items.first())
        .expect("forget proposal should be in the inbox");
    assert_eq!(approval["title"], "Forget memory: mimir:test:old-fact");
    assert_eq!(approval["rule_name"], "memory.curation");
    assert_eq!(approval["deliver"]["type"], "memory_forget");
    assert!(
        approval["body"]
            .as_str()
            .unwrap_or_default()
            .contains("outdated")
    );
    let id = approval["id"].as_str().unwrap().to_string();

    // Approving runs the forget through the deliverer and deletes the document.
    let out = run_mimir(&config, &["approve", &id, "--json"]).await;
    assert!(out.status.success(), "approve failed: {}", stderr(&out));
    let executed = json_output(&out).await;
    assert_eq!(executed["status"], "executed");
    let deletes = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|req| req.method == "DELETE")
        .count();
    assert_eq!(deletes, 1, "approval should delete the document once");

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

fn write_emlx_fixture(
    path: &Path,
    from: &str,
    subject: &str,
    date: &chrono::DateTime<Utc>,
    body: &str,
) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let raw = format!(
        "From: {from}\r\nTo: me@example.com\r\nSubject: {subject}\r\nDate: {}\r\nMessage-Id: <{}@example.com>\r\n\r\n{body}\r\n",
        date.to_rfc2822(),
        subject.replace(' ', "-")
    );
    std::fs::write(path, format!("{}\n{}", raw.len(), raw)).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn email_sense_indexes_apple_mail_triggers_rules_and_searches() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "healthy"})))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let mail_root = dir.path().join("Mail");
    let account = mail_root.join("V10").join("11111111-AAAA");
    std::fs::create_dir_all(account.join("Sync Issues.mbox")).unwrap();
    let now = Utc::now();
    write_emlx_fixture(
        &account.join("Inbox.mbox/abc/Data/Messages/1.emlx"),
        "Ticketmaster <news@ticketmaster.com>",
        "Tickets on sale Friday",
        &(now - ChronoDuration::minutes(5)),
        "Tickets for the concert go on sale Friday at 9am.",
    );
    write_emlx_fixture(
        &account.join("Inbox.mbox/abc/Data/Messages/2.emlx"),
        "Visa Office <visa@example.gov>",
        "Your visa application",
        &(now - ChronoDuration::days(10)),
        "Your visa has been approved.",
    );
    write_emlx_fixture(
        &account.join("Archive.mbox/abc/Data/Messages/3.emlx"),
        "Visa Office <visa@example.gov>",
        "Visa appointment booked",
        &(now - ChronoDuration::days(60)),
        "Your visa appointment is booked for Monday.",
    );
    write_emlx_fixture(
        &account.join("Sent Items.mbox/abc/Data/Messages/4.emlx"),
        "Me <me@example.com>",
        "Re: visa question",
        &(now - ChronoDuration::days(9)),
        "Thanks for confirming the visa.",
    );

    let config = write_config_with(
        &dir,
        &server.uri(),
        port,
        &format!(
            "[email]\nmail_root = \"{}\"\nsync_interval_secs = 1\ntrigger_window_hours = 72",
            mail_root.display()
        ),
    );
    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("email_tickets.toml"),
        r#"
name = "email.tickets"
[trigger]
kind = "email_received"
subject = "tickets"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Mail: {{subject}}"
body = "{{from}} — {{snippet}}"
"#,
    )
    .unwrap();

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));

    // The daemon syncs the mail store on its tick, emits an email trigger for
    // the recent inbox mail, and delivers the rule notification.
    let mut fired = false;
    for _ in 0..80 {
        let out = run_mimir(&config, &["decisions", "--json"]).await;
        if out.status.success() {
            let decisions = json_output(&out).await;
            if decisions.as_array().is_some_and(|items| {
                items.iter().any(|d| {
                    d["rule_name"] == "email.tickets"
                        && d["outcome"] == "notified"
                        && d["reason"]
                            .as_str()
                            .is_some_and(|r| r.contains("Mail: Tickets on sale Friday"))
                })
            }) {
                fired = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(fired, "recent inbox email should trigger the email rule");

    // Two inbox emails are indexed; the old one is suppressed, not triggered.
    let out = run_mimir(&config, &["email", "list", "--json"]).await;
    assert!(out.status.success(), "email list failed: {}", stderr(&out));
    let listed = json_output(&out).await;
    assert_eq!(listed.as_array().unwrap().len(), 2, "{listed}");
    assert_eq!(listed[0]["subject"], "Tickets on sale Friday");
    assert_eq!(listed[0]["account"], "outlook");
    assert_eq!(listed[0]["folder"], "Inbox");

    // Searching the local store finds inbox + archive mail, never sent mail.
    let out = run_mimir(&config, &["email", "search", "visa", "--json"]).await;
    assert!(
        out.status.success(),
        "email search failed: {}",
        stderr(&out)
    );
    let hits = json_output(&out).await;
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert!(hits.iter().all(|h| h["subject"] != "Re: visa question"));
    assert!(hits.iter().any(|h| h["folder"] == "Archive"));

    // A later sync does not fire the same email again.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let out = run_mimir(&config, &["decisions", "--json"]).await;
    let decisions = json_output(&out).await;
    let count = decisions
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["rule_name"] == "email.tickets")
        .count();
    assert_eq!(count, 1, "one decision per email: {decisions}");

    // Manual sync is idempotent.
    let out = run_mimir(&config, &["email", "sync", "--json"]).await;
    assert!(out.status.success(), "email sync failed: {}", stderr(&out));
    let report = json_output(&out).await;
    assert_eq!(report["new"], 0);
    assert_eq!(report["files"], 2);

    // Doctor reports the email check as ok.
    let out = run_mimir(&config, &["doctor", "--json"]).await;
    assert!(out.status.success(), "doctor failed: {}", stderr(&out));
    let checks = json_output(&out).await;
    assert!(
        checks
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["check"] == "email" && c["ok"] == true),
        "{checks}"
    );

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

#[tokio::test(flavor = "multi_thread")]
async fn rule_agent_reminder_proposal_waits_for_approval() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/default/banks/devansh/memories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "bank_id": "devansh",
            "items_count": 1,
            "async": true,
            "operation_id": "op-retain"
        })))
        .mount(&server)
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_mock = calls.clone();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_req: &wiremock::Request| {
            if calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_1",
                                "type": "function",
                                "function": {
                                    "name": "create_reminder",
                                    "arguments": "{\"title\":\"Check visa\",\"in\":\"3d\",\"notes\":\"Before the flight\"}"
                                }
                            }]
                        }
                    }]
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "I suggest a reminder to check your visa three days from now."
                        }
                    }]
                }))
            }
        })
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);
    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("flight_reminder.toml"),
        r#"
name = "flight.reminder"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"
[policy]
mode = "managed"
[action]
type = "agent_run"
goal = "Review the upcoming flight and propose any reminder needed."
tools = ["create_reminder"]
max_turns = 3
notify_title = "Flight check: {{title}}"
"#,
    )
    .unwrap();
    let ics = write_ics(&dir);

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["calendar", "import", ics.to_str().unwrap()]).await;
    assert!(out.status.success(), "import failed: {}", stderr(&out));

    let mut approvals: Vec<Value> = Vec::new();
    for _ in 0..100 {
        let out = run_mimir(&config, &["inbox", "--json"]).await;
        if out.status.success() {
            let value = json_output(&out).await;
            if let Some(items) = value.as_array()
                && items.len() >= 2
            {
                approvals = items.clone();
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(approvals.len(), 2, "{approvals:?}");
    let proposal = approvals
        .iter()
        .find(|approval| approval["deliver"]["type"] == "create_reminder")
        .expect("reminder proposal approval");
    assert_eq!(proposal["title"], "Create reminder: Check visa");
    assert!(
        proposal["body"]
            .as_str()
            .unwrap_or_default()
            .contains("Before the flight"),
        "{}",
        proposal["body"]
    );
    let main = approvals
        .iter()
        .find(|approval| approval["deliver"]["type"] == "notify")
        .expect("main suggestion approval");
    assert_eq!(main["title"], "Flight check: Flight NZ123 to Wellington");

    // Nothing is created before approval.
    let out = run_mimir(&config, &["reminders", "list", "--json"]).await;
    assert!(json_output(&out).await.as_array().unwrap().is_empty());

    let id = proposal["id"].as_str().unwrap().to_string();
    let out = run_mimir(&config, &["approve", &id, "--json"]).await;
    assert!(out.status.success(), "approve failed: {}", stderr(&out));
    let approved = json_output(&out).await;
    assert_eq!(approved["status"], "executed");

    let out = run_mimir(&config, &["reminders", "list", "--json"]).await;
    let reminders = json_output(&out).await;
    assert_eq!(reminders.as_array().unwrap().len(), 1);
    assert_eq!(reminders[0]["title"], "Check visa");
    assert_eq!(reminders[0]["source"], "rule:flight.reminder");
    assert_eq!(reminders[0]["notes"], "Before the flight");

    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

/// The LLM calls `create_calendar_event` in a `mimir run`: the event lands in
/// Mimir's calendar immediately (no inbox step for an interactive run), is
/// retained to Hindsight as a calendar document, and shows up in `mimir events`.
#[tokio::test(flavor = "multi_thread")]
async fn agent_adds_a_calendar_event_directly_in_run() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/default/banks/devansh/memories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "bank_id": "devansh",
            "items_count": 1,
            "async": true,
            "operation_id": "op-retain"
        })))
        .mount(&server)
        .await;
    let starts = (Utc::now() + ChronoDuration::hours(3)).to_rfc3339();
    let arguments = json!({
        "title": "Flat viewing",
        "starts_at": starts,
        "duration": "30m",
        "location": "Lavender Hill, Clapham",
        "description": "Ask about the boiler"
    })
    .to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_mock = calls.clone();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_req: &wiremock::Request| {
            if calls_for_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_1",
                                "type": "function",
                                "function": { "name": "create_calendar_event", "arguments": arguments }
                            }]
                        }
                    }]
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "Added the flat viewing to your calendar." }
                    }]
                }))
            }
        })
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let out = run_mimir(
        &config,
        &[
            "run",
            "I have a flat viewing today at 5pm in Lavender Hill, Clapham — add it to my calendar",
            "--verbose",
        ],
    )
    .await;
    assert!(out.status.success(), "run failed: {}", stderr(&out));
    assert!(
        stdout(&out).contains("Added the flat viewing to your calendar."),
        "{}",
        stdout(&out)
    );
    assert!(
        stderr(&out).contains("create_calendar_event"),
        "{}",
        stderr(&out)
    );

    // The event was retained to Hindsight as a calendar document.
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().any(|request| {
            request.url.path() == "/v1/default/banks/devansh/memories"
                && String::from_utf8_lossy(&request.body).contains("mimir:calendar:mimir:")
        }),
        "the created event should be retained as a calendar document: {:?}",
        requests
            .iter()
            .map(|r| format!("{} {}", r.url.path(), String::from_utf8_lossy(&r.body)))
            .collect::<Vec<_>>()
    );

    // The daemon's calendar view shows it (and nothing waited in the inbox).
    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["events", "--json"]).await;
    assert!(out.status.success(), "events failed: {}", stderr(&out));
    let events = json_output(&out).await;
    let stored = events
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["title"] == "Flat viewing")
        .unwrap_or_else(|| panic!("created event missing from {events}"));
    assert_eq!(stored["location"], "Lavender Hill, Clapham");
    assert_eq!(stored["account"], "mimir");
    let stored_start = chrono::DateTime::parse_from_rfc3339(stored["starts_at"].as_str().unwrap())
        .expect("stored start");
    let stored_end = chrono::DateTime::parse_from_rfc3339(stored["ends_at"].as_str().unwrap())
        .expect("stored end");
    assert_eq!(
        stored_end - stored_start,
        ChronoDuration::minutes(30),
        "{stored}"
    );
    let out = run_mimir(&config, &["inbox", "--json"]).await;
    assert!(
        json_output(&out).await.as_array().unwrap().is_empty(),
        "an interactive run creates the event without an inbox approval"
    );
    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

/// An `autonomous` rule with `autonomous_outcomes = ["calendar_event"]` writes
/// its calendar event straight to the calendar: no approval, and the event is
/// in the ledger.
#[tokio::test(flavor = "multi_thread")]
async fn autonomous_rule_adds_calendar_events_without_approval_when_allowed_by_kind() {
    let server = MockServer::start().await;
    mount_backend(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config_with(
        &dir,
        &server.uri(),
        port,
        "\n[actions]\nautonomous_outcomes = [\"calendar_event\"]\n",
    );
    let rules_dir = dir.path().join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(
        rules_dir.join("flight_checkin.toml"),
        r#"
name = "flight.checkin"
[trigger]
kind = "event_upcoming"
event_kind = "flight"
within = "24h"
[policy]
mode = "autonomous"
[action]
type = "notify"
title = "Flight check-in"
body = "Check in for {{title}}"
[deliver]
type = "calendar_event"
title = "Check in: {{title}}"
offset = "-1h"
duration = "45m"
location = "Auckland Airport"
"#,
    )
    .unwrap();
    let ics = write_ics(&dir);

    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["calendar", "import", ics.to_str().unwrap()]).await;
    assert!(out.status.success(), "import failed: {}", stderr(&out));

    let mut created = None;
    for _ in 0..100 {
        let out = run_mimir(&config, &["events", "--json"]).await;
        if out.status.success() {
            let events = json_output(&out).await;
            if let Some(found) = events
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["title"] == "Check in: Flight NZ123 to Wellington")
            {
                created = Some(found.clone());
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let created = created.expect("autonomous rule should have created the calendar event");
    assert_eq!(created["location"], "Auckland Airport");
    assert_eq!(created["account"], "mimir");

    let out = run_mimir(&config, &["inbox", "--json"]).await;
    assert!(
        json_output(&out).await.as_array().unwrap().is_empty(),
        "the allowed outcome kind must not be inboxed"
    );
    let out = run_mimir(&config, &["decisions", "--json"]).await;
    let decisions = json_output(&out).await;
    assert!(
        decisions.as_array().unwrap().iter().any(|decision| {
            decision["rule_name"] == "flight.checkin" && decision["outcome"] == "notified"
        }),
        "{decisions}"
    );
    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}

/// `mimir calendar add` stores an event in Mimir's calendar without a daemon
/// or an LLM (and retains it as a calendar document).
#[tokio::test(flavor = "multi_thread")]
async fn calendar_add_cli_stores_an_event_locally() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/default/banks/devansh/memories"))
        .and(body_string_contains("mimir:calendar:mimir:"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "bank_id": "devansh",
            "items_count": 1,
            "async": true,
            "operation_id": "op-retain"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = write_config(&dir, &server.uri(), port);

    let out = run_mimir(
        &config,
        &[
            "calendar",
            "add",
            "Flat viewing",
            "--at",
            "2026-12-22T17:00:00Z",
            "--duration",
            "30m",
            "--location",
            "Lavender Hill, Clapham",
            "--json",
        ],
    )
    .await;
    assert!(
        out.status.success(),
        "calendar add failed: {}",
        stderr(&out)
    );
    let created = json_output(&out).await;
    assert_eq!(created["title"], "Flat viewing");
    assert_eq!(created["location"], "Lavender Hill, Clapham");
    assert_eq!(created["account"], "mimir");
    assert_eq!(created["starts_at"], "2026-12-22T17:00:00Z");
    assert_eq!(created["ends_at"], "2026-12-22T17:30:00Z");
    assert!(
        created["document_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("mimir:calendar:mimir:mimir-")),
        "{created}"
    );

    // Rejections are clear: both or neither of --at/--in.
    let out = run_mimir(
        &config,
        &[
            "calendar",
            "add",
            "No time",
            "--at",
            "2026-12-22T17:00:00Z",
            "--in",
            "1h",
        ],
    )
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("either --at or --in"),
        "{}",
        stderr(&out)
    );

    // The stored event is what the daemon lists.
    let out = run_mimir(&config, &["start"]).await;
    assert!(out.status.success(), "start failed: {}", stderr(&out));
    let out = run_mimir(&config, &["events", "--json"]).await;
    let events = json_output(&out).await;
    assert_eq!(events.as_array().unwrap().len(), 1, "{events}");
    assert_eq!(events[0]["title"], "Flat viewing");
    let stop = run_mimir(&config, &["stop"]).await;
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
}
