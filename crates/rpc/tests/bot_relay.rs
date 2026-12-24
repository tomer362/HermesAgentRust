use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_rpc::RpcServer;
use hermes_rpc::transport::serve_stdio;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
}

impl Wire {
    async fn connect(server: RpcServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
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

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        frame
            .get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
    }
}

fn seed_install(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("config.yaml"), "{}\n").unwrap();
    let writer = root.join("profiles/writer");
    std::fs::create_dir_all(&writer).unwrap();
    std::fs::write(writer.join("config.yaml"), "{}\n").unwrap();
    std::fs::write(
        writer.join("profile.yaml"),
        "ui_meta:\n  hermes-bots:\n    shape: cloud\n",
    )
    .unwrap();
    let reader = root.join("profiles/reader");
    std::fs::create_dir_all(&reader).unwrap();
    std::fs::write(reader.join("config.yaml"), "{}\n").unwrap();
    writer
}

fn fixture(dir: &Path) -> PathBuf {
    let path = dir.join("fixture.json");
    std::fs::write(&path, "[]").unwrap();
    path
}

#[tokio::test]
async fn bot_relay_roster_drain_reply_and_delivery_list_roundtrip() {
    let temp = tempfile::tempdir().unwrap();
    let install = temp.path().join(".hermes");
    let writer = seed_install(&install);
    let server = RpcServer::with_fixture(writer.clone(), fixture(temp.path()));
    let mut wire = Wire::connect(server).await;

    let synced = wire
        .result(
            "bot_relay.roster.sync",
            json!({"agents": [
                {"profile": "reader", "handle": "reader", "connection_id": "cloud-1", "title": "Reader"},
                {"profile": "", "connection_id": "cloud-1"}
            ]}),
        )
        .await;
    assert_eq!(synced["count"], 1);
    let roster = hermes_tools::messaging::relay::read_remote_roster(&install);
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].profile, "reader");

    let target = roster[0].clone();
    let now = hermes_runtime::clock::Clock::now(&hermes_runtime::clock::SystemClock);
    let envelope = hermes_tools::messaging::relay::enqueue_envelope(
        &install, &target, "hello", "writer", "writer", now,
    )
    .unwrap();
    let first = wire.result("bot_relay.outbox.drain", json!({})).await;
    assert_eq!(first["envelopes"][0]["id"], envelope.id);
    let second = wire.result("bot_relay.outbox.drain", json!({})).await;
    assert_eq!(second["envelopes"][0]["id"], envelope.id);

    let replied = wire
        .result(
            "bot_relay.reply",
            json!({"id": envelope.id, "reply": "done"}),
        )
        .await;
    assert_eq!(replied["ok"], true);
    // First settled reply stands.
    wire.result(
        "bot_relay.reply",
        json!({"id": envelope.id, "error": "late", "reason": "delivery_timeout"}),
    )
    .await;
    let reply = hermes_tools::messaging::relay::read_reply(&install, &envelope.id).unwrap();
    assert_eq!(reply.reply, "done");
    assert!(reply.error.is_empty());
    let after = wire.result("bot_relay.outbox.drain", json!({})).await;
    assert_eq!(after["envelopes"], json!([]));

    // Delivery status strip reads target profile receipts for the sender profile.
    let receipt = hermes_tools::messaging::dm::DeliveryReceipt {
        delivery_id: "a".repeat(32),
        status: "queued".to_owned(),
        message: "Message from 🤖 Writer (@writer): status?".to_owned(),
        author: Some(hermes_tools::messaging::author::TurnAuthor {
            id: "bot:writer".to_owned(),
            name: "writer".to_owned(),
            is_bot: true,
            hops: None,
            origin: None,
        }),
        admission_id: Some("adm".to_owned()),
        profile_home: Some(
            install
                .join("profiles/reader")
                .to_string_lossy()
                .into_owned(),
        ),
        session_id: Some("chat".to_owned()),
        created_at: Some(hermes_runtime::clock::Clock::now(
            &hermes_runtime::clock::SystemClock,
        )),
        expects_reply: Some(true),
        ..Default::default()
    };
    hermes_tools::messaging::dm::write_delivery_receipt(&install.join("profiles/reader"), &receipt)
        .unwrap();
    let listed = wire
        .result("bot_delivery.list", json!({"profile": "writer"}))
        .await;
    assert_eq!(listed["sender"], "writer");
    assert_eq!(listed["deliveries"][0]["delivery_id"], "a".repeat(32));
    assert_eq!(listed["deliveries"][0]["target"], "reader");
    assert_eq!(listed["deliveries"][0]["preview"], "status?");
    assert_eq!(listed["deliveries"][0]["state"], "queued");
}

#[tokio::test]
async fn bot_relay_errors_are_typed_and_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let install = temp.path().join(".hermes");
    let writer = seed_install(&install);
    let server = RpcServer::with_fixture(writer, fixture(temp.path()));
    let mut wire = Wire::connect(server).await;

    let missing_id = wire.error("bot_relay.reply", json!({})).await;
    assert_eq!(missing_id["code"], 4093);
    let bad_id = wire
        .error("bot_relay.reply", json!({"id": "../evil", "reply": "x"}))
        .await;
    assert_eq!(bad_id["code"], 4094);
    let extra = wire
        .error(
            "bot_relay.reply",
            json!({"id": "a".repeat(32), "extra": true}),
        )
        .await;
    assert_eq!(extra["code"], 4000);

    let bad_deliver = wire
        .error(
            "bot_relay.deliver",
            json!({"id": "bad", "profile": "reader", "message": "x"}),
        )
        .await;
    assert_eq!(bad_deliver["code"], 4090);
    assert_eq!(bad_deliver["data"]["reason"], "invalid_params");
    let ghost = wire
        .error(
            "bot_relay.deliver",
            json!({"id": "b".repeat(32), "profile": "ghost", "message": "x"}),
        )
        .await;
    assert_eq!(ghost["code"], 4092);
    assert_eq!(ghost["data"]["reason"], "unknown_profile");
    let no_authority = wire
        .error(
            "bot_relay.deliver",
            json!({"id": "b".repeat(32), "profile": "reader", "message": "x"}),
        )
        .await;
    assert_eq!(no_authority["code"], 5094);
    assert_eq!(no_authority["data"]["reason"], "runtime_unavailable");

    let unknown_list = wire
        .error("bot_delivery.list", json!({"profile": "ghost"}))
        .await;
    assert_eq!(unknown_list["code"], 4092);
    assert_eq!(unknown_list["data"]["reason"], "unknown_profile");
}
