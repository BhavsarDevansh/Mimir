//! Slice 0 end-to-end test: the real `mimir` binary, a temp config, a
//! wiremock Hindsight + LLM backend, and the flight-preparation journey:
//!
//!   calendar import -> retain doc + typed event -> scheduler emits
//!   event.upcoming -> rule gathers evidence -> agent run -> inbox suggestion
//!   -> approve -> feedback retained.

use std::net::TcpListener;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

async fn run_mimir(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mimir"))
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .await
        .expect("run mimir")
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
    assert_eq!(status["rules"], 1);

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
