use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::serve_stdio;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
}

impl Wire {
    async fn connect(server: RpcServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(512 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        tokio::spawn(async move {
            let _ = serve_stdio(server, server_read, server_write).await;
        });
        let (client_read, client_write) = tokio::io::split(client_io);
        let mut wire = Self {
            reader: BufReader::new(client_read),
            writer: client_write,
            next_id: 1,
        };
        let ready = wire.read_frame().await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        wire
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(&frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        loop {
            let frame = self.read_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
        }
    }

    async fn read_frame(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before a frame arrived");
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            return serde_json::from_str(line).expect("valid frame json");
        }
    }

    async fn wait_completions(&mut self, count: usize) -> Vec<Value> {
        let mut completions = Vec::new();
        while completions.len() < count {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && frame["params"]["type"] == "message.complete"
            {
                completions.push(frame["params"]["payload"].clone());
            }
        }
        completions
    }
}

fn write_fixture(dir: &tempfile::TempDir, steps: &str) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, steps).expect("write fixture");
    path
}

#[tokio::test]
async fn session_model_reasoning_branch_and_fork_methods() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[{"reply": {"type": "text", "chunks": ["Hello"]}}]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    let caps = wire
        .request("client.capabilities", json!({"server_requests": true}))
        .await;
    assert!(caps["result"]["server_requests"].as_array().unwrap().len() >= 7);

    let created = wire
        .request("session.create", json!({"title": "Parent"}))
        .await;
    let parent = created["result"]["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .request("prompt.submit", json!({"session_id": parent, "text": "hi"}))
        .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));
    let completion = wire.wait_completions(1).await;
    assert_eq!(completion[0]["text"], "Hello");

    let model = wire
        .request("config.get", json!({"key": "model", "session_id": parent}))
        .await;
    assert_eq!(model["result"]["value"], "(scripted fixture)");

    let set_model = wire
        .request(
            "config.set",
            json!({"key": "model", "value": "custom-model", "session_id": parent}),
        )
        .await;
    assert_eq!(set_model["result"]["value"], "custom-model");
    assert_eq!(set_model["result"]["scope"], "session");
    let got = wire
        .request("config.get", json!({"key": "model", "session_id": parent}))
        .await;
    assert_eq!(got["result"]["value"], "custom-model");

    let reasoning = wire
        .request(
            "config.set",
            json!({"key": "reasoning", "value": "high", "session_id": parent}),
        )
        .await;
    assert_eq!(reasoning["result"]["value"], "high");
    let got = wire
        .request(
            "config.get",
            json!({"key": "reasoning", "session_id": parent}),
        )
        .await;
    assert_eq!(got["result"]["value"], "high");
    let invalid = wire
        .request(
            "config.set",
            json!({"key": "reasoning", "value": "nonsense", "session_id": parent}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], 4002);

    let mutated = wire
        .request(
            "session.mutate",
            json!({
                "session_id": parent,
                "operation": "model",
                "payload": {"model": "m-two", "provider": "p-two"}
            }),
        )
        .await;
    assert_eq!(mutated["result"]["model"], "m-two");
    assert_eq!(mutated["result"]["provider"], "p-two");
    let mutated = wire
        .request(
            "session.mutate",
            json!({
                "session_id": parent,
                "operation": "reasoning",
                "payload": {"effort": "low"}
            }),
        )
        .await;
    assert_eq!(mutated["result"]["value"], "low");
    let resumed = wire
        .request("session.resume", json!({"session_id": parent}))
        .await;
    assert_eq!(resumed["result"]["info"]["model"], "m-two");
    assert_eq!(resumed["result"]["info"]["provider"], "p-two");
    assert_eq!(resumed["result"]["info"]["reasoning_effort"], "low");

    let branch = wire
        .request(
            "session.branch",
            json!({"session_id": parent, "name": "Fork One", "idempotency_key": "b-1"}),
        )
        .await;
    assert!(branch.get("error").is_none(), "{branch}");
    let child = branch["result"]["session_id"].as_str().unwrap().to_owned();
    assert_ne!(child, parent);
    assert_eq!(branch["result"]["parent"], parent);
    assert_eq!(branch["result"]["title"], "Fork One");
    assert_eq!(branch["result"]["message_count"], 2);
    assert_eq!(branch["result"]["messages"][0]["text"], "hi");
    assert_eq!(branch["result"]["messages"][1]["text"], "Hello");
    let branch_retry = wire
        .request(
            "session.branch",
            json!({"session_id": parent, "name": "Fork One", "idempotency_key": "b-1"}),
        )
        .await;
    assert_eq!(branch_retry["result"]["session_id"], child);

    let fork = wire
        .request(
            "session.fork",
            json!({"session_id": parent, "name": "Fork Two"}),
        )
        .await;
    assert!(fork.get("error").is_none(), "{fork}");
    let fork_id = fork["result"]["session_id"].as_str().unwrap().to_owned();
    assert_ne!(fork_id, parent);
    assert_ne!(fork_id, child);
    assert_eq!(fork["result"]["title"], "Fork Two");

    let stored = wire
        .request(
            "session.branch_stored",
            json!({"parent_session_id": parent}),
        )
        .await;
    assert!(stored.get("error").is_none(), "{stored}");
    assert_eq!(stored["result"]["messages_omitted"], true);
    assert!(stored["result"].get("messages").is_none());
    assert_eq!(stored["result"]["message_count"], 2);
    let stored_child = stored["result"]["session_id"].as_str().unwrap().to_owned();
    let resumed = wire
        .request("session.resume", json!({"session_id": stored_child}))
        .await;
    assert_eq!(resumed["result"]["messages"].as_array().unwrap().len(), 2);

    let mutate_branch = wire
        .request(
            "session.mutate",
            json!({
                "session_id": parent,
                "operation": "branch",
                "payload": {"name": "Mutate Fork"}
            }),
        )
        .await;
    assert!(
        mutate_branch["result"]["branched_session_id"]
            .as_str()
            .is_some_and(|id| id != parent),
        "{mutate_branch}"
    );
}

struct DelayRunner;

#[async_trait]
impl TurnRunner for DelayRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "delay-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        if request.text == "slow" {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let _ = events
            .send(TurnEvent::Text {
                delta: format!("reply:{}", request.text),
            })
            .await;
        let response = format!("reply:{}", request.text);
        Ok(TurnOutcome {
            response,
            usage: TokenUsage::default(),
            model: "delay-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

#[tokio::test]
async fn busy_admission_queues_steers_redirects_and_drains() {
    let dir = tempfile::tempdir().unwrap();
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(DelayRunner));
    let mut wire = Wire::connect(server).await;
    let created = wire.request("session.create", json!({})).await;
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();

    // Default interrupt mode keeps the legacy 4009 busy refusal for unqueued prompts.
    let submitted = wire
        .request("prompt.submit", json!({"session_id": sid, "text": "slow"}))
        .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));
    let busy = wire
        .request(
            "prompt.submit",
            json!({"session_id": sid, "text": "second"}),
        )
        .await;
    assert_eq!(busy["error"]["code"], 4009);
    let queued = wire
        .request(
            "prompt.submit",
            json!({"session_id": sid, "text": "queued", "queued": true}),
        )
        .await;
    assert_eq!(queued["result"], json!({"status": "queued"}));
    let redirected = wire
        .request(
            "session.redirect",
            json!({"session_id": sid, "text": "correction"}),
        )
        .await;
    assert_eq!(
        redirected["result"],
        json!({"status": "redirected", "text": "correction"})
    );
    let completions = wire.wait_completions(2).await;
    assert_eq!(completions[0]["text"], "reply:slow");
    assert_eq!(completions[1]["text"], "reply:queued");

    // Queue mode admits a busy prompt without the explicit `queued` flag.
    let busy_mode = wire.request("config.get", json!({"key": "busy"})).await;
    assert_eq!(busy_mode["result"]["value"], "interrupt");
    let set_busy = wire
        .request("config.set", json!({"key": "busy", "value": "queue"}))
        .await;
    assert_eq!(set_busy["result"]["value"], "queue");
    let got_busy = wire.request("config.get", json!({"key": "busy"})).await;
    assert_eq!(got_busy["result"]["value"], "queue");

    let submitted = wire
        .request("prompt.submit", json!({"session_id": sid, "text": "slow"}))
        .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));
    let queued = wire
        .request("prompt.submit", json!({"session_id": sid, "text": "next"}))
        .await;
    assert_eq!(queued["result"], json!({"status": "queued"}));
    let completions = wire.wait_completions(2).await;
    assert_eq!(completions[0]["text"], "reply:slow");
    assert_eq!(completions[1]["text"], "reply:next");

    let idle = wire
        .request(
            "session.redirect",
            json!({"session_id": sid, "text": "late"}),
        )
        .await;
    assert_eq!(idle["result"]["status"], "rejected");
}

#[tokio::test]
async fn stored_session_title_history_archive_and_include_archived_listing() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[{"reply": {"type": "text", "chunks": ["Hello"]}}]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    let created = wire
        .request("session.create", json!({"title": "Stored Original"}))
        .await;
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .request("prompt.submit", json!({"session_id": sid, "text": "hello"}))
        .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));
    let completions = wire.wait_completions(1).await;
    assert_eq!(completions[0]["text"], "Hello");
    let closed = wire
        .request("session.close", json!({"session_id": sid}))
        .await;
    assert_eq!(closed["result"]["closed"], true);

    // Stored (non-live) sessions support title read/rename and history export.
    let read = wire
        .request("session.title", json!({"session_id": sid}))
        .await;
    assert_eq!(read["result"]["title"], "Stored Original");
    let renamed = wire
        .request(
            "session.title",
            json!({"session_id": sid, "title": "Stored Rename"}),
        )
        .await;
    assert_eq!(renamed["result"]["title"], "Stored Rename");
    assert_eq!(renamed["result"]["pending"], false);
    let read = wire
        .request("session.title", json!({"session_id": sid}))
        .await;
    assert_eq!(read["result"]["title"], "Stored Rename");

    let history = wire
        .request("session.history", json!({"session_id": sid}))
        .await;
    assert_eq!(history["result"]["count"], 2);
    assert_eq!(history["result"]["messages"][0]["text"], "hello");
    assert_eq!(history["result"]["messages"][1]["text"], "Hello");

    let archived = wire
        .request(
            "session.archive",
            json!({"session_id": sid, "archived": true}),
        )
        .await;
    assert_eq!(archived["result"]["archived"], true);
    let listed = wire.request("session.list", json!({})).await;
    assert!(
        listed["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != sid)
    );
    let listed_all = wire
        .request("session.list", json!({"include_archived": true}))
        .await;
    let row = listed_all["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == sid)
        .expect("archived stored session listed with include_archived");
    assert_eq!(row["archived"], true);
    assert_eq!(row["pinned"], false);
    assert_eq!(row["title"], "Stored Rename");

    let unarchived = wire
        .request(
            "session.archive",
            json!({"session_id": sid, "archived": false}),
        )
        .await;
    assert_eq!(unarchived["result"]["archived"], false);
    let listed_all = wire
        .request("session.list", json!({"include_archived": true}))
        .await;
    let row = listed_all["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == sid)
        .expect("unarchived row listed");
    assert_eq!(row["archived"], false);
}
