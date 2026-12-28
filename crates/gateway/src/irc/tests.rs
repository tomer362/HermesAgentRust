use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::delivery::DeliveryTarget;

fn config(server: &str, port: u16) -> IrcConfig {
    IrcConfig {
        server: server.to_owned(),
        port,
        nickname: "testbot".to_owned(),
        channel: "#test".to_owned(),
        use_tls: false,
        server_password: "spass".to_owned(),
        nickserv_password: "npass".to_owned(),
        allowed_users: vec!["alice".to_owned(), "carol".to_owned()],
        max_message_length: 450,
        connect_timeout_ms: 5_000,
        auto_reconnect: false,
        reconnect_initial_ms: 10,
        reconnect_max_ms: 20,
        send_delay_ms: 0,
        nickserv_settle_ms: 0,
    }
}

#[test]
fn parses_irc_lines_and_extracts_nicks() {
    let message = parse_irc_message("PING :server.example.com");
    assert_eq!(message.command, "PING");
    assert_eq!(message.params, vec!["server.example.com"]);
    assert!(message.prefix.is_empty());

    let message = parse_irc_message(":nick!user@host PRIVMSG #chan :hello there");
    assert_eq!(message.prefix, "nick!user@host");
    assert_eq!(message.command, "PRIVMSG");
    assert_eq!(message.params, vec!["#chan", "hello there"]);
    assert_eq!(extract_nick(&message.prefix), "nick");

    let malformed = parse_irc_message(":justaprefix");
    assert_eq!(malformed.prefix, "justaprefix");
    assert_eq!(malformed.command, "");
    assert!(malformed.params.is_empty());
}

#[test]
fn markdown_stripping_and_byte_aware_chunking() {
    assert_eq!(
        strip_markdown("[click here](https://example.com)"),
        "click here (https://example.com)"
    );
    assert_eq!(
        strip_markdown("![alt](https://example.com/img.png)"),
        "https://example.com/img.png"
    );
    assert_eq!(strip_markdown("**bold** and `code`"), "bold and code");
    assert_eq!(strip_markdown("a _word_ b"), "a word b");

    let text = "あ".repeat(300);
    let chunks = split_message(&text, "#test", 450);
    assert!(chunks.len() > 1);
    for chunk in &chunks {
        let line = format!("PRIVMSG #test :{chunk}\r\n");
        assert!(line.len() <= 512, "line over 512 bytes: {}", line.len());
    }
    assert_eq!(chunks.concat(), text);

    let spaced = "hello world this is a fairly long line with spaces";
    let chunks = chunk_paragraph(spaced, 12);
    assert!(chunks.iter().all(|chunk| chunk.len() <= 12));
    assert_eq!(chunks.join(" "), spaced);
}

#[test]
fn config_parses_extra_with_env_fallback() {
    let mut extra = BTreeMap::new();
    extra.insert("server".into(), json!("irc.extra.test"));
    extra.insert("use_tls".into(), json!(false));
    extra.insert("allowed_users".into(), json!(["Alice", "Bob"]));
    let env = |name: &str| match name {
        "IRC_CHANNEL" => Some("#from-env".to_owned()),
        "IRC_PORT" => Some("6667".to_owned()),
        "IRC_NICKNAME" => Some("envbot".to_owned()),
        "IRC_SERVER_PASSWORD" => Some("secret".to_owned()),
        _ => None,
    };
    let parsed = IrcConfig::from_extra(&extra, &env);
    assert_eq!(parsed.server, "irc.extra.test");
    assert_eq!(parsed.channel, "#from-env");
    assert_eq!(parsed.port, 6667);
    assert_eq!(parsed.nickname, "envbot");
    assert!(!parsed.use_tls);
    assert_eq!(parsed.server_password, "secret");
    assert_eq!(parsed.allowed_users, vec!["Alice", "Bob"]);
    assert!(parsed.configured());

    let env_tls = |name: &str| (name == "IRC_USE_TLS").then(|| "yes".to_owned());
    let mut empty = BTreeMap::new();
    empty.insert("use_tls".into(), json!(false));
    assert!(IrcConfig::from_extra(&empty, &env_tls).use_tls);
}

#[test]
fn normalize_privmsg_gates_channels_actions_and_allowlist() {
    let platform = IrcPlatform::new(config("127.0.0.1", 1)).unwrap();
    platform.set_current_nick("testbot");

    // Addressed channel message strips the nick prefix and routes to the channel.
    let event = platform
        .normalize_privmsg("alice", "#test", "testbot: hello there")
        .unwrap();
    assert_eq!(event.text, "hello there");
    assert_eq!(event.source.chat_id, "#test");
    assert_eq!(event.source.chat_type, ChatType::Group);
    assert_eq!(event.source.user_id.as_deref(), Some("alice"));
    assert!(event.message_id.is_some());

    // Unaddressed channel chatter is ignored.
    assert!(
        platform
            .normalize_privmsg("alice", "#test", "just talking")
            .is_none()
    );
    // Mention via comma and space prefixes.
    assert_eq!(
        platform
            .normalize_privmsg("alice", "#test", "testbot, ping")
            .unwrap()
            .text,
        "ping"
    );
    assert_eq!(
        platform
            .normalize_privmsg("alice", "#test", "TESTBOT hi")
            .unwrap()
            .text,
        "hi"
    );

    // CTCP ACTION normalizes to an emote line; other CTCP is ignored.
    let action = platform
        .normalize_privmsg("carol", "testbot", "\x01ACTION waves\x01")
        .unwrap();
    assert_eq!(action.text, "* carol waves");
    assert_eq!(action.source.chat_type, ChatType::Dm);
    assert_eq!(action.source.chat_id, "carol");
    assert!(
        platform
            .normalize_privmsg("carol", "testbot", "\x01VERSION\x01")
            .is_none()
    );
    // Own messages and senders outside the legacy allowlist are ignored.
    assert!(
        platform
            .normalize_privmsg("testbot", "#test", "testbot: self")
            .is_none()
    );
    assert!(
        platform
            .normalize_privmsg("eve", "#test", "testbot: hello")
            .is_none()
    );
}

#[test]
fn authz_names_registry_settings_and_delivery_wire_irc() {
    let names = authz_names();
    let mut source = SessionSource::new(PlatformId::new("irc"), "#test");
    source.chat_type = ChatType::Group;
    source.user_id = Some("Alice".to_owned());
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed = |name: &str| (name == "IRC_ALLOWED_USERS").then(|| "Alice".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let allow_all = |name: &str| (name == "IRC_ALLOW_ALL_USERS").then(|| "true".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));

    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("irc").unwrap();
    assert_eq!(entry.authz, names);
    assert_eq!(
        entry.required_env,
        vec!["IRC_SERVER".to_owned(), "IRC_CHANNEL".to_owned()]
    );
    let mut block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    block.extra.insert("server".into(), json!("irc.example"));
    block.extra.insert("channel".into(), json!("#hermes"));
    let adapter = registry.create_adapter("irc", &block).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("irc"));
    assert_eq!(adapter.capabilities().max_message_length, Some(450));

    let settings = crate::settings::GatewaySettings::from_config(
        &json!({
            "gateway": {"irc": {"nickname": "shorthand"}},
            "platforms": {"irc": {"enabled": true, "server": "irc.example", "channel": "#x"}}
        }),
        &|_| None,
    );
    let parsed = settings.platform("irc").unwrap();
    assert_eq!(parsed.extra["nickname"], json!("shorthand"));
    assert_eq!(parsed.extra["server"], json!("irc.example"));

    let known = |name: &str| matches!(name, "irc" | "telegram");
    let target = DeliveryTarget::parse("irc:#hermes", None, known);
    assert_eq!(target.platform.as_str(), "irc");
    assert_eq!(target.chat_id.as_deref(), Some("#hermes"));
    assert_eq!(target.to_target_string(), "irc:#hermes");
    let home = DeliveryTarget::parse("irc", None, known);
    assert!(home.chat_id.is_none());
}

async fn recv_line(rx: &mut mpsc::Receiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for IRC line")
        .expect("line channel closed")
}

async fn recv_matching(
    rx: &mut mpsc::Receiver<String>,
    predicate: impl Fn(&str) -> bool,
) -> String {
    loop {
        let line = recv_line(rx).await;
        if predicate(&line) {
            return line;
        }
    }
}

#[tokio::test]
async fn loopback_irc_connect_join_inbound_and_chunked_outbound() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (observed_tx, mut observed_rx) = mpsc::channel::<String>(128);
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read_half, mut writer) = socket.into_split();
        let mut reader = BufReader::new(read_half);
        let mut registered = false;
        loop {
            let mut line = String::new();
            let count = reader.read_line(&mut line).await.unwrap();
            if count == 0 {
                break;
            }
            let line = line.trim_end_matches(['\r', '\n']).to_owned();
            let _ = observed_tx.send(line.clone()).await;
            if !registered {
                if line.starts_with("USER ") {
                    writer
                        .write_all(b"PING :server.example\r\n:srv 001 testbot :Welcome\r\n")
                        .await
                        .unwrap();
                    writer.flush().await.unwrap();
                    registered = true;
                }
                continue;
            }
            if line.starts_with("JOIN ") {
                writer
                    .write_all(
                        b":alice!u@h PRIVMSG #test :testbot: hello there\r\n\
                          :alice!u@h PRIVMSG #test :not addressed\r\n\
                          :carol!u@h PRIVMSG testbot :\x01ACTION waves\x01\r\n\
                          :eve!u@h PRIVMSG #test :testbot: denied\r\n",
                    )
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            }
        }
    });

    let platform = Arc::new(IrcPlatform::new(config("127.0.0.1", address.port())).unwrap());
    assert!(platform.connect().await.unwrap());
    assert!(platform.is_connected());
    assert_eq!(platform.current_nick(), "testbot");

    // Handshake lines and keepalive are observed in order.
    assert_eq!(recv_line(&mut observed_rx).await, "PASS spass");
    assert!(recv_line(&mut observed_rx).await.starts_with("NICK "));
    assert!(recv_line(&mut observed_rx).await.starts_with("USER "));
    assert_eq!(recv_line(&mut observed_rx).await, "PONG :server.example");
    assert_eq!(
        recv_line(&mut observed_rx).await,
        "PRIVMSG NickServ :IDENTIFY npass"
    );
    assert_eq!(recv_line(&mut observed_rx).await, "JOIN #test");

    let (inbound_tx, mut inbound_rx) = mpsc::channel(16);
    let shutdown = CancellationToken::new();
    let listen = {
        let platform = Arc::clone(&platform);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(inbound_tx, shutdown).await })
    };

    let first = tokio::time::timeout(Duration::from_secs(3), inbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello there");
    assert_eq!(first.source.chat_id, "#test");
    assert_eq!(first.source.chat_type, ChatType::Group);
    assert_eq!(first.source.user_id.as_deref(), Some("alice"));
    let second = tokio::time::timeout(Duration::from_secs(3), inbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.text, "* carol waves");
    assert_eq!(second.source.chat_type, ChatType::Dm);
    assert_eq!(second.source.chat_id, "carol");
    // Unaddressed and unauthorized lines were dropped before the inbound channel.
    assert!(inbound_rx.try_recv().is_err());

    // Outbound chunking strips markdown and respects the 512-byte line budget.
    let long = format!("**bold** [link](https://example.test) {}", "あ".repeat(200));
    let result = platform.send("#test", &long, None, None).await;
    assert!(result.success);
    let mut privmsgs = Vec::new();
    loop {
        let line = recv_line(&mut observed_rx).await;
        if line.starts_with("PRIVMSG #test :") {
            privmsgs.push(line);
            if privmsgs.len() >= 2 {
                break;
            }
        }
    }
    for line in &privmsgs {
        assert!(line.len() + 2 <= 512, "line too long: {}", line.len());
        assert!(!line.contains("**"));
    }
    assert!(privmsgs[0].contains("bold link (https://example.test)"));
    assert!(privmsgs.iter().any(|line| line.contains("あ")));

    let invalid = platform.send("#has space", "hi", None, None).await;
    assert!(!invalid.success);
    assert_eq!(invalid.error_kind, Some(SendErrorKind::BadFormat));

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), listen).await;
    platform.disconnect().await.unwrap();
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        recv_matching(&mut observed_rx, |line| line.starts_with("QUIT")),
    )
    .await;
    server.abort();
}

#[test]
fn config_parses_reconnect_pacing_and_multichannel_settings() {
    let mut extra = BTreeMap::new();
    extra.insert("server".into(), json!("irc.example"));
    extra.insert("channel".into(), json!("#a,#b"));
    extra.insert("auto_reconnect".into(), json!(false));
    extra.insert("reconnect_initial_ms".into(), json!(25));
    extra.insert("reconnect_max_ms".into(), json!(5));
    extra.insert("send_delay_ms".into(), json!(50));
    extra.insert("nickserv_settle_ms".into(), json!(75));
    let parsed = IrcConfig::from_extra(&extra, &|_: &str| None);
    assert!(!parsed.auto_reconnect);
    assert_eq!(parsed.reconnect_initial_ms, 25);
    assert_eq!(parsed.reconnect_max_ms, 25);
    assert_eq!(parsed.send_delay_ms, 50);
    assert_eq!(parsed.nickserv_settle_ms, 75);
    let env = |name: &str| match name {
        "IRC_AUTO_RECONNECT" => Some("true".to_owned()),
        "IRC_RECONNECT_INITIAL_MS" => Some("40".to_owned()),
        "IRC_RECONNECT_MAX_MS" => Some("80".to_owned()),
        "IRC_SEND_DELAY_MS" => Some("0".to_owned()),
        _ => None,
    };
    let parsed = IrcConfig::from_extra(&BTreeMap::new(), &env);
    assert!(parsed.auto_reconnect);
    assert_eq!(parsed.reconnect_initial_ms, 40);
    assert_eq!(parsed.reconnect_max_ms, 80);
    assert_eq!(parsed.send_delay_ms, 0);
}

#[tokio::test]
async fn loopback_irc_reconnects_after_dropped_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for index in 1..=2 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read_half, mut writer) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let mut registered = false;
            loop {
                let mut line = String::new();
                let count = reader.read_line(&mut line).await.unwrap();
                if count == 0 {
                    break;
                }
                if line.starts_with("USER ") {
                    writer
                        .write_all(b"PING :srv\r\n:srv 001 testbot :Welcome\r\n")
                        .await
                        .unwrap();
                    writer.flush().await.unwrap();
                    registered = true;
                } else if registered && line.starts_with("JOIN ") {
                    writer
                        .write_all(
                            format!(":alice!u@h PRIVMSG #test :testbot: hello {index}\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    writer.flush().await.unwrap();
                    if index == 1 {
                        // Drop the first connection; the adapter must reconnect on its own.
                        break;
                    }
                }
            }
        }
    });
    let mut settings = config("127.0.0.1", address.port());
    settings.auto_reconnect = true;
    settings.reconnect_initial_ms = 10;
    settings.reconnect_max_ms = 20;
    let platform = Arc::new(IrcPlatform::new(settings).unwrap());
    assert!(platform.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listen = {
        let platform = Arc::clone(&platform);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let first = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello 1");
    let second = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.text, "hello 2");
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listen)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    platform.disconnect().await.unwrap();
    server.abort();
}
