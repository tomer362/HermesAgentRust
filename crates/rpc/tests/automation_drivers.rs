#![forbid(unsafe_code)]

//! RPC automation drivers: goal auto-continuation through the production `auxiliary.goal_judge`
//! route, `/loop` idle wakeups and `/heartbeat` idle wakeups, with scripted fixtures and loopback
//! HTTP auxiliary responses only.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hermes_rpc::RpcServer;
use hermes_rpc::transport::serve_stdio;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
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

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }

    async fn read_frame(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(15), self.reader.read_line(&mut line))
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

    async fn wait_event(&mut self, mut matches: impl FnMut(&Value) -> bool) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && matches(&frame["params"])
            {
                return frame["params"].clone();
            }
        }
    }
}

fn write_fixture(dir: &tempfile::TempDir, replies: &[Value]) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, Value::Array(replies.to_vec()).to_string()).unwrap();
    path
}

fn text(chunk: &str) -> Value {
    json!({"reply":{"type":"text","chunks":[chunk]}})
}

fn completion(content: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":content}}]})
}

fn server(replies: Vec<Value>) -> (SocketAddr, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let task = thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in replies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(20) =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!(
                        "expected request {} from the auxiliary provider: {error}",
                        seen.len() + 1
                    ),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            seen.push(serde_json::from_slice(&bytes[header_end..]).unwrap());
            let body = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    (address, task)
}

#[tokio::test]
async fn goal_auto_continuation_judges_runs_gates_and_emits_rpc_notices() {
    let (address, task) = server(vec![
        completion(r#"{"verdict":"continue","reason":"one more step"}"#),
        completion(r#"{"verdict":"done","reason":"verified"}"#),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "auxiliary:\n  goal_judge:\n    provider: custom\n    model: judge-model\n    base_url: http://{address}/v1\n    timeout: 10\n"
        ),
    )
    .unwrap();
    let fixture = write_fixture(&dir, &[text("all done")]);
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "RPC Goal"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let set = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal Finish the feature"}),
        )
        .await;
    let output = set["output"].as_str().unwrap();
    assert!(
        output.contains("Goal set (20-turn budget): Finish the feature"),
        "{output}"
    );
    assert!(
        output.contains("After each turn, a judge model checks"),
        "{output}"
    );
    let gate = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal gate add echo ok"}),
        )
        .await;
    assert!(
        gate["output"]
            .as_str()
            .unwrap()
            .contains("Gate added: $ echo ok")
    );

    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "work on it"}),
        )
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));

    let mut completions = Vec::new();
    let mut notices = Vec::new();
    loop {
        let event = wire.read_frame().await;
        assert_eq!(event["method"], "event", "{event}");
        let params = &event["params"];
        match params["type"].as_str().unwrap_or("") {
            "message.complete" => {
                completions.push(params["payload"].clone());
            }
            "status.update" => {
                notices.push(params["payload"].clone());
            }
            _ => {}
        }
        if completions.len() >= 2
            && notices.iter().any(|notice| {
                notice["kind"] == "goal"
                    && notice["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("Goal achieved"))
            })
        {
            break;
        }
    }
    assert_eq!(completions[0]["text"], "all done");
    assert_eq!(completions[1]["text"], "all done");
    assert!(
        notices.iter().any(|notice| {
            notice["kind"] == "goal"
                && notice["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Continuing toward goal (1/20)"))
        }),
        "{notices:?}"
    );
    assert!(
        notices.iter().any(|notice| {
            notice["kind"] == "goal"
                && notice["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Goal achieved: verified"))
        }),
        "{notices:?}"
    );

    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0]["model"], "judge-model");
    assert!(seen[0].to_string().contains("Finish the feature"));
    assert!(seen[0].to_string().contains("all done"));
    assert!(seen[1].to_string().contains("all done"));

    let control = wire
        .result("session.control.read", json!({"session_id": sid}))
        .await;
    assert_eq!(control["control"]["goal"]["status"], "done");
    assert_eq!(control["control"]["goal"]["turns_used"], 2);
    assert_eq!(control["control"]["goal"]["gates"][0]["last_exit_code"], 0);
    let gate_list = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal gate list"}),
        )
        .await;
    assert!(
        gate_list["output"]
            .as_str()
            .unwrap()
            .contains("- 1. $ echo ok ✓ passing"),
        "{gate_list}"
    );
    let status = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal status"}),
        )
        .await;
    assert!(
        status["output"].as_str().unwrap().contains("Goal done"),
        "{status}"
    );
}

#[tokio::test]
async fn rpc_loop_and_heartbeat_idle_drivers_fire_fixture_turns() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("config.yaml"), "{}\n").unwrap();
    let fixture_path = write_fixture(&dir, &[text("loop checked")]);
    let server = RpcServer::with_fixture(root.clone(), fixture_path.clone());
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "Drivers"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // `/loop` without --later is due immediately; the idle poller fires it.
    let loop_set = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/loop 5m check CI --times 1"}),
        )
        .await;
    assert!(
        loop_set["output"]
            .as_str()
            .unwrap()
            .contains("Loop set (every 5m): check CI"),
        "{loop_set}"
    );
    let complete = wire
        .wait_event(|params| {
            params["type"] == "message.complete" && params["payload"]["text"] == "loop checked"
        })
        .await;
    assert_eq!(complete["payload"]["status"], "complete");
    let loop_done = wire
        .wait_event(|params| {
            params["type"] == "status.update"
                && params["payload"]["kind"] == "loop"
                && params["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Loop finished"))
        })
        .await;
    assert!(
        loop_done["payload"]["text"]
            .as_str()
            .unwrap()
            .contains("ran 1/1 times")
    );
    let control = wire
        .result("session.control.read", json!({"session_id": sid}))
        .await;
    assert_eq!(control["control"]["loop"]["status"], "done");
    assert_eq!(control["control"]["loop"]["ticks_fired"], 1);

    // `/heartbeat` set then made due directly in state_meta: the same idle driver fires it.
    let heartbeat_set = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/heartbeat every 10m check heartbeat"}),
        )
        .await;
    assert!(
        heartbeat_set["output"]
            .as_str()
            .unwrap()
            .contains("Heartbeat set (every 10m): check heartbeat"),
        "{heartbeat_set}"
    );
    // Each ProfileBackend turn opens the fixture fresh; give the heartbeat turn its reply.
    std::fs::write(
        &fixture_path,
        Value::Array(vec![text("heartbeat checked")]).to_string(),
    )
    .unwrap();
    let row = json!({
        "prompt": "check heartbeat",
        "interval_seconds": 600,
        "status": "active",
        "created_at": 1.0,
        "last_fired_at": 0.0,
        "fire_count": 0,
    });
    hermes_sqlite::state_meta_set_sync(&root, &format!("heartbeat:{sid}"), &row.to_string())
        .unwrap();
    let heartbeat_complete = wire
        .wait_event(|params| {
            params["type"] == "message.complete" && params["payload"]["text"] == "heartbeat checked"
        })
        .await;
    assert_eq!(heartbeat_complete["payload"]["status"], "complete");
    let control = wire
        .result("session.control.read", json!({"session_id": sid}))
        .await;
    assert_eq!(control["control"]["heartbeat"]["status"], "active");
    assert_eq!(control["control"]["heartbeat"]["fire_count"], 1);
    assert_eq!(control["control"]["heartbeat"]["prompt"], "check heartbeat");
}
