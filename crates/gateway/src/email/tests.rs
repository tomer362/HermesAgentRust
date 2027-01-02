use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::delivery::{CronDeliveryRequest, DeliveryRouter, DeliveryTarget};
use crate::platform::SendErrorKind;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn config_parsing_defaults_and_security_modes() {
    let mut extra = BTreeMap::new();
    extra.insert("imap_host".into(), json!("imap.extra.test"));
    extra.insert("smtp_port".into(), json!(465));
    extra.insert("skip_attachments".into(), json!(true));
    let env = |name: &str| match name {
        "EMAIL_ADDRESS" => Some("bot@example.com".to_owned()),
        "EMAIL_PASSWORD" => Some("secret".to_owned()),
        "EMAIL_SMTP_HOST" => Some("smtp.example.com".to_owned()),
        "EMAIL_IMAP_PORT" => Some("1993".to_owned()),
        "EMAIL_ALLOW_ALL_USERS" => Some("true".to_owned()),
        _ => None,
    };
    let parsed = EmailConfig::from_extra(&extra, &env);
    assert_eq!(parsed.address, "bot@example.com");
    assert_eq!(parsed.password, "secret");
    assert_eq!(parsed.imap_host, "imap.extra.test");
    assert_eq!(parsed.imap_port, 1993);
    assert_eq!(parsed.imap_security, MailSecurity::Tls);
    assert_eq!(parsed.smtp_host, "smtp.example.com");
    assert_eq!(parsed.smtp_port, 465);
    assert_eq!(parsed.smtp_security, MailSecurity::Tls);
    assert!(parsed.skip_attachments);
    assert!(parsed.require_authenticated_sender);
    assert_eq!(parsed.poll_interval_secs, DEFAULT_POLL_INTERVAL);
    assert_eq!(parsed.max_message_length, MAX_MESSAGE_LENGTH);

    // Unknown security mode must fall back to secure defaults, never plaintext.
    let mut extra = BTreeMap::new();
    extra.insert("imap_security".into(), json!("bogus"));
    extra.insert("smtp_security".into(), json!("bogus"));
    extra.insert("smtp_port".into(), json!(1025));
    extra.insert("require_authenticated_sender".into(), json!(false));
    let defaults = EmailConfig::from_extra(&extra, &|_| None);
    assert_eq!(defaults.imap_security, MailSecurity::Tls);
    assert_eq!(defaults.smtp_security, MailSecurity::StartTls);
    assert!(!defaults.require_authenticated_sender);
    let trust_env = EmailConfig::from_extra(&BTreeMap::new(), &|name| {
        (name == "EMAIL_TRUST_FROM_HEADER").then(|| "true".to_owned())
    });
    assert!(!trust_env.require_authenticated_sender);
    assert_eq!(
        MailSecurity::parse("ssl", MailSecurity::Plain),
        MailSecurity::Tls
    );
    assert_eq!(
        MailSecurity::parse("plain", MailSecurity::Tls),
        MailSecurity::Plain
    );
}

#[test]
fn address_header_body_and_automation_helpers() {
    assert_eq!(
        extract_email_address("John Doe <john@example.com>"),
        "john@example.com"
    );
    assert_eq!(
        extract_email_address("Doe, John <John@Example.com>"),
        "john@example.com"
    );
    assert_eq!(
        extract_email_address("\"Victim <victim@example.com>\" <attacker@evil.test>"),
        "attacker@evil.test"
    );
    assert_eq!(
        extract_email_address("Plain <user@example.com>"),
        "user@example.com"
    );
    for raw in [
        "a@x.com, b@y.com",
        "Group: a@x.com, b@y.com;",
        "<>",
        "a@x.test <john@example.com>",
        "attacker@evil.test, <victim@x>",
        "John",
        "Doe <victim@example.com,attacker@evil.test>",
        "Doe <victim@example.com@evil.test>",
        "\"victim@x.test, attacker@evil.com",
        "Kevin <Kevin@example.com>",
    ] {
        let result = extract_email_address(raw);
        if raw.contains("Kevin") {
            assert_ne!(result, "kevin@example.com", "{raw}");
        } else {
            assert_eq!(result, "", "{raw}");
        }
    }
    assert_eq!(decode_header_value("=?utf-8?B?TWVyaGFiYQ==?="), "Merhaba");
    assert_eq!(
        decode_header_value("=?utf-8?Q?Hello_World?="),
        "Hello World"
    );
    assert!(!decode_header_value("=?garbage?B?%%%?=").is_empty());

    let headers = parse_headers(b"Content-Type: multipart/alternative; boundary=bb\r\n\r\n");
    let (mime, params) = parse_content_type(header_first(&headers, "content-type"));
    assert_eq!(mime, "multipart/alternative");
    assert_eq!(params["boundary"], "bb");
    let html_only = b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Hello <b>world</b></p>";
    let (headers_raw, body_raw) = split_headers_body(html_only);
    assert_eq!(
        extract_text_from_entity(&parse_headers(headers_raw), body_raw),
        "Hello world"
    );
    let multipart = b"Content-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/html\r\n\r\n<p>HTML</p>\r\n--b\r\nContent-Type: text/plain\r\n\r\nPlain body\r\n--b--\r\n";
    let (headers_raw, body_raw) = split_headers_body(multipart);
    assert_eq!(
        extract_text_from_entity(&parse_headers(headers_raw), body_raw).trim(),
        "Plain body"
    );
    let quoted = b"Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nHello=20world=\r\n!";
    let (headers_raw, body_raw) = split_headers_body(quoted);
    assert_eq!(
        extract_text_from_entity(&parse_headers(headers_raw), body_raw),
        "Hello world!"
    );
    let automated = parse_headers(
        b"Auto-Submitted: auto-replied\r\nPrecedence: bulk\r\nX-Auto-Response-Suppress: All\r\nList-Unsubscribe: <mailto:x>\r\n",
    );
    assert!(is_automated_sender("alice@example.com", &automated));
    assert!(is_automated_sender("noreply@example.com", &BTreeMap::new()));
    assert!(!is_automated_sender("alice@example.com", &BTreeMap::new()));
}

fn auth_headers(value: &str) -> BTreeMap<String, Vec<String>> {
    parse_headers(format!("Authentication-Results: {value}\r\n").as_bytes())
}

#[test]
fn sender_authentication_dmarc_spf_dkim_and_pinning() {
    let from = "alice@example.com";
    let (ok, reason) = verify_sender_authentication(
        &auth_headers("mx.bot.test; dmarc=pass header.from=example.com"),
        from,
        "mx.bot.test",
    );
    assert!(ok, "{reason}");
    assert_eq!(reason, "dmarc=pass");
    let (ok, _) = verify_sender_authentication(
        &auth_headers("mx.bot.test; dmarc=pass header.from=evil.test"),
        from,
        "mx.bot.test",
    );
    assert!(!ok);
    let (ok, reason) = verify_sender_authentication(
        &auth_headers("mx.bot.test; spf=pass smtp.mailfrom=mail.example.com"),
        from,
        "mx.bot.test",
    );
    assert!(ok, "{reason}");
    let (ok, _) = verify_sender_authentication(
        &auth_headers("mx.bot.test; spf=pass smtp.mailfrom=evil.test"),
        from,
        "mx.bot.test",
    );
    assert!(!ok);
    let (ok, reason) = verify_sender_authentication(
        &auth_headers("mx.bot.test; dkim=pass header.d=example.com header.s=x"),
        from,
        "mx.bot.test",
    );
    assert!(ok, "{reason}");
    let (ok, _) = verify_sender_authentication(
        &auth_headers("mx.bot.test; dkim=pass header.d=evil.test"),
        from,
        "mx.bot.test",
    );
    assert!(!ok);
    let (ok, reason) = verify_sender_authentication(&BTreeMap::new(), from, "mx.bot.test");
    assert!(!ok && reason == "no Authentication-Results header");
    let (ok, reason) = verify_sender_authentication(
        &auth_headers("mx.bot.test; dmarc=pass header.from=example.com"),
        from,
        "",
    );
    assert!(
        !ok && reason == "authserv-id is not configured; refusing to trust Authentication-Results"
    );
    let (ok, reason) = verify_sender_authentication(
        &auth_headers("other.test; dmarc=pass header.from=example.com"),
        from,
        "mx.bot.test",
    );
    assert!(!ok && reason == "no Authentication-Results from trusted authserv-id");
    // Topmost header only: an attacker-supplied result cannot win, and a second trusted one cannot rescue.
    let two = parse_headers(
        b"Authentication-Results: attacker.test; dmarc=pass header.from=example.com\r\nAuthentication-Results: mx.bot.test; dmarc=pass header.from=example.com\r\n",
    );
    assert!(!verify_sender_authentication(&two, from, "mx.bot.test").0);
    // Non-ASCII local/domain never folds onto ASCII identity for alignment.
    let msg = auth_headers("mx.bot.test; dmarc=pass header.from=kx.com");
    assert!(!verify_sender_authentication(&msg, "a@\u{212a}x.com", "mx.bot.test").0);
    // Quoted comment cannot smuggle a verdict.
    let (ok, _) = verify_sender_authentication(
        &auth_headers(
            "mx.bot.test; dkim=fail (dmarc=pass header.from=example.com) header.d=evil.test",
        ),
        from,
        "mx.bot.test",
    );
    assert!(!ok);
}

fn candidate(sender: &str, authenticated: bool) -> HeaderCandidate {
    HeaderCandidate {
        uid: "1".to_owned(),
        sender_addr: sender.to_owned(),
        sender_name: sender.to_owned(),
        subject: "x".to_owned(),
        message_id: "<m@x>".to_owned(),
        in_reply_to: String::new(),
        date: String::new(),
        sender_authenticated: authenticated,
        auth_reason: if authenticated {
            "dmarc=pass".to_owned()
        } else {
            "no header".to_owned()
        },
    }
}

#[tokio::test]
async fn sender_allowlist_self_automated_and_authentication_gate() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".env"),
        "EMAIL_ALLOWED_USERS=alice@example.com\n",
    )
    .unwrap();
    hermes_config::credentials::activate(dir.path());
    let config = EmailConfig {
        address: "hermes@bot.test".to_owned(),
        password: "pw".to_owned(),
        require_authenticated_sender: true,
        ..EmailConfig::default()
    };
    let platform = EmailPlatform::new(config);
    assert!(!platform.sender_accepted(&candidate("hermes@bot.test", true)));
    assert!(!platform.sender_accepted(&candidate("noreply@example.com", true)));
    assert!(!platform.sender_accepted(&candidate("alice@example.com", false)));
    assert!(platform.sender_accepted(&candidate("alice@example.com", true)));
    // Local-part-only allowlist entries never authorize another domain.
    std::fs::write(dir.path().join(".env"), "EMAIL_ALLOWED_USERS=alice\n").unwrap();
    hermes_config::credentials::activate(dir.path());
    assert!(!platform.sender_accepted(&candidate("alice@example.com", true)));
    // Empty allowlist denies unless allow-all opts in; allow-all still requires sender auth.
    std::fs::write(dir.path().join(".env"), "\n").unwrap();
    hermes_config::credentials::activate(dir.path());
    assert!(!platform.sender_accepted(&candidate("alice@example.com", true)));
    std::fs::write(
        dir.path().join(".env"),
        "EMAIL_ALLOW_ALL_USERS=true\nEMAIL_AUTHSERV_ID=mx.bot.test\n",
    )
    .unwrap();
    hermes_config::credentials::activate(dir.path());
    assert!(platform.sender_accepted(&candidate("stranger@example.org", true)));
    assert!(!platform.sender_accepted(&candidate("stranger@example.org", false)));
    // Unauthenticated opt-out accepts header-only senders.
    let relaxed = EmailPlatform::new(EmailConfig {
        address: "hermes@bot.test".to_owned(),
        password: "pw".to_owned(),
        require_authenticated_sender: false,
        ..EmailConfig::default()
    });
    assert!(relaxed.sender_accepted(&candidate("stranger@example.org", false)));
}

#[derive(Clone)]
struct FakeMail {
    uid: String,
    raw: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum FakeImapIdMode {
    #[default]
    Absent,
    Accept,
    Reject,
}

#[derive(Default)]
struct FakeImap {
    mails: Mutex<Vec<FakeMail>>,
    seen: Mutex<HashSet<String>>,
    commands: Mutex<Vec<String>>,
    id_mode: Mutex<FakeImapIdMode>,
    fail_login: AtomicBool,
    fail_unseen: AtomicBool,
}

async fn serve_imap(fake: Arc<FakeImap>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let fake = Arc::clone(&fake);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                if write.write_all(b"* OK ready\r\n").await.is_err() {
                    return;
                }
                let mut seq = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                    seq += 1;
                    let mut parts = trimmed.splitn(3, ' ');
                    let tag = parts.next().unwrap_or("A0000").to_owned();
                    let command = parts.next().unwrap_or("").to_ascii_uppercase();
                    let rest = parts.next().unwrap_or("").to_owned();
                    fake.commands.lock().unwrap().push(command.clone());
                    match command.as_str() {
                        "CAPABILITY" => {
                            let mode = *fake.id_mode.lock().unwrap();
                            let caps = if mode == FakeImapIdMode::Absent {
                                "IMAP4rev1"
                            } else {
                                "IMAP4rev1 ID"
                            };
                            let _ = write
                                .write_all(
                                    format!(
                                        "* CAPABILITY {caps}\r\n{tag} OK CAPABILITY completed\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "ID" => {
                            let mode = *fake.id_mode.lock().unwrap();
                            match mode {
                                FakeImapIdMode::Accept => {
                                    let _ = write
                                        .write_all(
                                            format!("* ID NIL\r\n{tag} OK ID completed\r\n")
                                                .as_bytes(),
                                        )
                                        .await;
                                }
                                FakeImapIdMode::Reject => {
                                    let _ = write
                                        .write_all(format!("{tag} BAD ID rejected\r\n").as_bytes())
                                        .await;
                                }
                                FakeImapIdMode::Absent => {
                                    let _ = write
                                        .write_all(
                                            format!(
                                                "{tag} BAD ID unsupported\r\n* BYE Unknown command.\r\n"
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                    break;
                                }
                            }
                        }
                        "LOGIN" => {
                            if fake.fail_login.load(Ordering::Relaxed) {
                                let _ = write
                                    .write_all(format!("{tag} NO login failed\r\n").as_bytes())
                                    .await;
                            } else {
                                let _ = write
                                    .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                                    .await;
                            }
                        }
                        "SELECT" => {
                            let _ = write
                                .write_all(
                                    format!(
                                        "* 0 EXISTS\r\n{tag} OK [READ-WRITE] SELECT completed\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "UID" => {
                            let mut sub = rest.splitn(3, ' ');
                            let subcommand = sub.next().unwrap_or("").to_ascii_uppercase();
                            let arg1 = sub.next().unwrap_or("").to_owned();
                            let arg2 = sub.next().unwrap_or("").to_owned();
                            match subcommand.as_str() {
                                "SEARCH" => {
                                    if arg1.eq_ignore_ascii_case("UNSEEN")
                                        && fake.fail_unseen.load(Ordering::Relaxed)
                                    {
                                        let _ = write
                                            .write_all(
                                                format!("{tag} NO search failed\r\n").as_bytes(),
                                            )
                                            .await;
                                        let _ = write.flush().await;
                                        continue;
                                    }
                                    let uids: Vec<String> = if arg1.eq_ignore_ascii_case("UNSEEN") {
                                        let seen = fake.seen.lock().unwrap();
                                        fake.mails
                                            .lock()
                                            .unwrap()
                                            .iter()
                                            .filter(|mail| !seen.contains(&mail.uid))
                                            .map(|mail| mail.uid.clone())
                                            .collect()
                                    } else {
                                        fake.mails
                                            .lock()
                                            .unwrap()
                                            .iter()
                                            .map(|mail| mail.uid.clone())
                                            .collect()
                                    };
                                    let _ = write
                                        .write_all(
                                            format!(
                                                "* SEARCH {}\r\n{tag} OK SEARCH completed\r\n",
                                                uids.join(" ")
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                }
                                "FETCH" => {
                                    let mail = fake
                                        .mails
                                        .lock()
                                        .unwrap()
                                        .iter()
                                        .find(|mail| mail.uid == arg1)
                                        .cloned();
                                    if let Some(mail) = mail {
                                        let header_end = mail
                                            .raw
                                            .windows(4)
                                            .position(|window| window == b"\r\n\r\n")
                                            .map(|index| index + 4)
                                            .unwrap_or(mail.raw.len());
                                        let payload: &[u8] = if arg2.contains("BODY.PEEK") {
                                            &mail.raw[..header_end]
                                        } else {
                                            &mail.raw
                                        };
                                        let label = if arg2.contains("BODY.PEEK") {
                                            "BODY[HEADER.FIELDS (FROM SUBJECT MESSAGE-ID IN-REPLY-TO DATE AUTHENTICATION-RESULTS)]"
                                        } else {
                                            "RFC822"
                                        };
                                        let head = format!(
                                            "* {} FETCH (UID {} {} {{{}}}\r\n",
                                            seq,
                                            mail.uid,
                                            label,
                                            payload.len()
                                        );
                                        let _ = write.write_all(head.as_bytes()).await;
                                        let _ = write.write_all(payload).await;
                                        let _ = write
                                            .write_all(
                                                format!(")\r\n{tag} OK FETCH completed\r\n")
                                                    .as_bytes(),
                                            )
                                            .await;
                                    } else {
                                        let _ = write
                                            .write_all(
                                                format!("{tag} OK FETCH completed\r\n").as_bytes(),
                                            )
                                            .await;
                                    }
                                }
                                "STORE" => {
                                    fake.seen.lock().unwrap().insert(arg1);
                                    let _ = write
                                        .write_all(
                                            format!("{tag} OK STORE completed\r\n").as_bytes(),
                                        )
                                        .await;
                                }
                                _ => {
                                    let _ =
                                        write.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                                }
                            }
                        }
                        "LOGOUT" => {
                            let _ = write
                                .write_all(
                                    format!("* BYE\r\n{tag} OK LOGOUT completed\r\n").as_bytes(),
                                )
                                .await;
                            break;
                        }
                        _ => {
                            let _ = write.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                        }
                    }
                    let _ = write.flush().await;
                }
            });
        }
    });
    port
}

#[derive(Clone, Debug)]
struct SentMail {
    from: String,
    to: String,
    data: String,
}

#[derive(Default)]
struct FakeSmtp {
    messages: Mutex<Vec<SentMail>>,
    fail_auth: AtomicBool,
    reject_rcpt: AtomicBool,
}

async fn serve_smtp(fake: Arc<FakeSmtp>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let fake = Arc::clone(&fake);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let _ = write.write_all(b"220 localhost ESMTP\r\n").await;
                let mut from = String::new();
                let mut to = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                        let _ = write
                            .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                            .await;
                    } else if upper.starts_with("AUTH PLAIN") {
                        if fake.fail_auth.load(Ordering::Relaxed) {
                            let _ = write.write_all(b"535 authentication failed\r\n").await;
                        } else {
                            let _ = write.write_all(b"235 authenticated\r\n").await;
                        }
                    } else if upper == "AUTH LOGIN" {
                        let _ = write.write_all(b"334 VXNlcm5hbWU6\r\n").await;
                        let mut user = String::new();
                        let _ = reader.read_line(&mut user).await;
                        let _ = write.write_all(b"334 UGFzc3dvcmQ6\r\n").await;
                        let mut pass = String::new();
                        let _ = reader.read_line(&mut pass).await;
                        if fake.fail_auth.load(Ordering::Relaxed) {
                            let _ = write.write_all(b"535 authentication failed\r\n").await;
                        } else {
                            let _ = write.write_all(b"235 authenticated\r\n").await;
                        }
                    } else if upper.starts_with("MAIL FROM:") {
                        from = trimmed[10..]
                            .trim_start_matches('<')
                            .trim_end_matches('>')
                            .to_owned();
                        let _ = write.write_all(b"250 OK\r\n").await;
                    } else if upper.starts_with("RCPT TO:") {
                        to = trimmed[8..]
                            .trim_start_matches('<')
                            .trim_end_matches('>')
                            .to_owned();
                        if fake.reject_rcpt.load(Ordering::Relaxed) {
                            let _ = write.write_all(b"550 mailbox unavailable\r\n").await;
                        } else {
                            let _ = write.write_all(b"250 OK\r\n").await;
                        }
                    } else if upper == "DATA" {
                        let _ = write
                            .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                            .await;
                        let mut data = String::new();
                        loop {
                            let mut data_line = String::new();
                            if reader.read_line(&mut data_line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            if data_line == ".\r\n" || data_line == ".\n" {
                                break;
                            }
                            if let Some(unstuffed) = data_line.strip_prefix("..") {
                                data.push('.');
                                data.push_str(unstuffed);
                            } else {
                                data.push_str(&data_line);
                            }
                        }
                        fake.messages.lock().unwrap().push(SentMail {
                            from: from.clone(),
                            to: to.clone(),
                            data,
                        });
                        let _ = write.write_all(b"250 OK queued\r\n").await;
                    } else if upper == "QUIT" {
                        let _ = write.write_all(b"221 Bye\r\n").await;
                        break;
                    } else if upper == "RSET" || upper == "NOOP" {
                        let _ = write.write_all(b"250 OK\r\n").await;
                    } else {
                        let _ = write.write_all(b"502 command not implemented\r\n").await;
                    }
                    let _ = write.flush().await;
                }
            });
        }
    });
    port
}

fn config(imap_port: u16, smtp_port: u16) -> EmailConfig {
    EmailConfig {
        address: "hermes@bot.test".to_owned(),
        password: "pw".to_owned(),
        imap_host: "127.0.0.1".to_owned(),
        imap_port,
        imap_security: MailSecurity::Plain,
        imap_tls_verify: false,
        smtp_host: "127.0.0.1".to_owned(),
        smtp_port,
        smtp_security: MailSecurity::Plain,
        smtp_tls_verify: false,
        poll_interval_secs: 1,
        skip_attachments: false,
        require_authenticated_sender: true,
        authserv_id: "mx.bot.test".to_owned(),
        max_message_length: MAX_MESSAGE_LENGTH,
        profile: None,
        outbound_charset: OutboundCharset::Auto,
        answers_unknown_senders: false,
        reconnect_initial_secs: DEFAULT_RECONNECT_INITIAL_SECONDS,
        reconnect_max_secs: DEFAULT_RECONNECT_MAX_SECONDS,
        reconnect_attention_after_secs: DEFAULT_RECONNECT_ATTENTION_AFTER_SECONDS,
    }
}

fn raw_plain(
    from: &str,
    subject: &str,
    message_id: &str,
    auth: Option<&str>,
    body: &str,
) -> Vec<u8> {
    let mut text = format!(
        "From: {from}\r\nTo: hermes@bot.test\r\nSubject: {subject}\r\nMessage-ID: {message_id}\r\nDate: Mon, 1 Jan 2026 00:00:00 +0000\r\n"
    );
    if let Some(auth) = auth {
        text.push_str(&format!("Authentication-Results: {auth}\r\n"));
    }
    text.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\n");
    text.push_str(body);
    text.into_bytes()
}

fn raw_multipart_with_png(from: &str, subject: &str, message_id: &str, auth: &str) -> Vec<u8> {
    let png = b"\x89PNG\r\n\x1a\npng-bytes";
    let mut text = format!(
        "From: {from}\r\nTo: hermes@bot.test\r\nSubject: {subject}\r\nMessage-ID: {message_id}\r\nIn-Reply-To: <none>\r\nAuthentication-Results: {auth}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=outer\r\n\r\n--outer\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello body\r\n--outer\r\nContent-Type: image/png; name=\"pic.png\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"pic.png\"\r\n\r\n"
    );
    text.push_str(&base64_encode(png));
    text.push_str("\r\n--outer--\r\n");
    text.into_bytes()
}

fn decode_captured_text(data: &str) -> String {
    let (headers_raw, body_raw) = split_headers_body(data.as_bytes());
    let headers = parse_headers(headers_raw);
    let decoded = decode_transfer_body(&headers, body_raw);
    String::from_utf8_lossy(&decoded).into_owned()
}

fn captured_headers(data: &str) -> BTreeMap<String, Vec<String>> {
    let (headers_raw, _) = split_headers_body(data.as_bytes());
    parse_headers(headers_raw)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_imap_smtp_inbound_outbound_media_and_ledger() {
    let _guard = ENV_LOCK.lock().await;
    let imap = Arc::new(FakeImap::default());
    let smtp = Arc::new(FakeSmtp::default());
    let imap_port = serve_imap(imap.clone()).await;
    let smtp_port = serve_smtp(smtp.clone()).await;
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(profile.path().join(".env"), "EMAIL_ALLOW_ALL_USERS=true\n").unwrap();
    hermes_config::credentials::activate(profile.path());
    let mut cfg = config(imap_port, smtp_port);
    cfg.profile = Some(profile.path().to_path_buf());
    let platform = Arc::new(
        EmailPlatform::new(cfg).with_media_policy(MediaPolicy::from_profile(profile.path())),
    );
    assert!(platform.connect().await.unwrap());
    assert!(platform.fatal_error().is_none());

    // Messages arriving after connect baseline.
    {
        let mut mails = imap.mails.lock().unwrap();
        mails.push(FakeMail {
            uid: "1".to_owned(),
            raw: raw_multipart_with_png(
                "Alice <alice@example.com>",
                "Help me",
                "<msg-alice@example.com>",
                "mx.bot.test; dmarc=pass header.from=example.com",
            ),
        });
        mails.push(FakeMail {
            uid: "2".to_owned(),
            raw: raw_plain(
                "Bob <bob@example.org>",
                "Re: Existing thread",
                "<msg-bob@example.org>",
                Some("mx.bot.test; spf=pass smtp.mailfrom=example.org"),
                "reply body",
            ),
        });
        mails.push(FakeMail {
            uid: "3".to_owned(),
            raw: raw_plain(
                "Alice <alice@example.com>",
                "Spoofed",
                "<msg-spoof@example.com>",
                None,
                "forged body",
            ),
        });
        mails.push(FakeMail {
            uid: "4".to_owned(),
            raw: raw_plain(
                "Nobody <noreply@example.com>",
                "Automated",
                "<msg-auto@example.com>",
                Some("mx.bot.test; dmarc=pass header.from=example.com"),
                "robot body",
            ),
        });
        mails.push(FakeMail {
            uid: "5".to_owned(),
            raw: raw_plain(
                "Hermes <hermes@bot.test>",
                "Self",
                "<msg-self@bot.test>",
                Some("mx.bot.test; dmarc=pass header.from=bot.test"),
                "self body",
            ),
        });
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let dispatched = platform.poll_once(&tx).await.unwrap();
    assert_eq!(dispatched, 2);
    let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.source.platform.as_str(), "email");
    assert_eq!(first.source.chat_id, "alice@example.com");
    assert_eq!(first.source.chat_name.as_deref(), Some("Alice"));
    assert!(first.text.contains("[Subject: Help me]"));
    assert!(first.text.contains("Hello body"));
    assert_eq!(first.message_type, MessageType::Photo);
    assert_eq!(first.media.len(), 1);
    assert!(
        std::path::Path::new(&first.media[0].location)
            .starts_with(profile.path().join("cache/images"))
    );
    assert_eq!(first.message_id.as_deref(), Some("<msg-alice@example.com>"));
    assert_eq!(second.source.chat_id, "bob@example.org");
    assert!(!second.text.contains("[Subject:"));
    assert_eq!(second.text, "reply body");
    // Poll again: all UIDs were marked seen, nothing dispatches twice.
    assert_eq!(platform.poll_once(&tx).await.unwrap(), 0);

    // Outbound reply threads to Alice's last subject/message-id.
    let before = smtp.messages.lock().unwrap().len();
    let sent = platform
        .send("alice@example.com", "Thanks!\nLine two", None, None)
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let messages = smtp.messages.lock().unwrap().clone();
    assert_eq!(messages.len(), before + 1);
    let reply = messages.last().unwrap();
    assert_eq!(reply.from, "hermes@bot.test");
    assert_eq!(reply.to, "alice@example.com");
    let headers = captured_headers(&reply.data);
    assert_eq!(
        decode_header_value(header_first(&headers, "subject")),
        "Re: Help me"
    );
    assert_eq!(
        header_first(&headers, "in-reply-to"),
        "<msg-alice@example.com>"
    );
    assert_eq!(
        decode_captured_text(&reply.data).trim_end(),
        "Thanks!\nLine two"
    );

    // Media policy blocks credential files before any SMTP call.
    let secret = profile.path().join(".env");
    let before = smtp.messages.lock().unwrap().len();
    let blocked = platform
        .send_media(
            "alice@example.com",
            &crate::platform::MediaAttachment {
                kind: MessageType::Document,
                location: secret.to_string_lossy().into_owned(),
                mime_type: Some("text/plain".to_owned()),
                file_name: Some(".env".to_owned()),
            },
            Some("secret"),
        )
        .await;
    assert!(!blocked.success);
    assert_eq!(blocked.error_kind, Some(SendErrorKind::Forbidden));
    assert_eq!(smtp.messages.lock().unwrap().len(), before);
    let cache = profile.path().join("cache/images");
    std::fs::create_dir_all(&cache).unwrap();
    let image = cache.join("ok.png");
    std::fs::write(&image, b"png-bytes").unwrap();
    let attached = platform
        .send_media(
            "alice@example.com",
            &crate::platform::MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".to_owned()),
                file_name: Some("ok.png".to_owned()),
            },
            Some("caption"),
        )
        .await;
    assert!(attached.success, "{:?}", attached.error);
    let messages = smtp.messages.lock().unwrap().clone();
    assert_eq!(messages.len(), before + 1);
    let with_attachment = messages.last().unwrap();
    assert!(with_attachment.data.contains("multipart/mixed"));
    assert!(with_attachment.data.contains("filename=\"ok.png\""));

    // Chunking sends one SMTP message per chunk and reports continuation ids.
    let mut chunk_cfg = config(imap_port, smtp_port);
    chunk_cfg.max_message_length = 40;
    let chunker = EmailPlatform::new(chunk_cfg);
    let before = smtp.messages.lock().unwrap().len();
    let long = "word ".repeat(30);
    let chunked = chunker.send("bob@example.org", &long, None, None).await;
    assert!(chunked.success, "{:?}", chunked.error);
    let sent_count = smtp.messages.lock().unwrap().len() - before;
    assert!(sent_count >= 3, "{sent_count}");
    assert_eq!(chunked.continuation_message_ids.len(), sent_count - 1);

    // Delivery ledger integration records the email target outcome.
    let target = DeliveryTarget::parse("email:alice@example.com", None, |name| name == "email");
    assert_eq!(target.platform.as_str(), "email");
    let temporary = tempfile::tempdir().unwrap();
    let ledger = hermes_sqlite::SqliteDeliveryLedger::open(temporary.path().to_owned());
    let router = DeliveryRouter::with_ledger(ledger.clone());
    let request = CronDeliveryRequest {
        execution_id: "exec-email",
        job_id: "job-email",
        session_key: "sess-email",
        content: "ledger email",
        adapter_profile: None,
        targets: &[target],
    };
    let results = router.deliver_cron(
        &request,
        |_target, content| {
            let platform = Arc::clone(&platform);
            let result = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(platform.send(
                    "alice@example.com",
                    content,
                    None,
                    None,
                ))
            });
            crate::delivery::DeliveryResult {
                target: "email:alice@example.com".to_owned(),
                success: result.success,
                message_id: result.message_id,
                error: result.error,
            }
        },
        100.0,
    );
    assert!(results[0].result.success, "{:?}", results[0].result.error);
    let rows = ledger.list().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].platform.as_deref(), Some("email"));
    assert_eq!(rows[0].chat_id.as_deref(), Some("alice@example.com"));
    assert_eq!(rows[0].state, hermes_sqlite::DeliveryState::Delivered);

    // Transport error mapping (550 recipient rejection is a non-retryable bad format).
    smtp.reject_rcpt.store(true, Ordering::Relaxed);
    let rejected = platform.send("alice@example.com", "hi", None, None).await;
    assert!(!rejected.success);
    assert_eq!(rejected.error_kind, Some(SendErrorKind::BadFormat));
    smtp.reject_rcpt.store(false, Ordering::Relaxed);
    platform.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_reports_missing_configuration_and_smtp_auth_failure() {
    let missing = EmailPlatform::new(EmailConfig::default());
    assert!(!missing.connect().await.unwrap());
    let (code, _, retryable) = missing.fatal_error().unwrap();
    assert_eq!(code, "email_missing_configuration");
    assert!(!retryable);

    let imap = Arc::new(FakeImap::default());
    let smtp = Arc::new(FakeSmtp::default());
    smtp.fail_auth.store(true, Ordering::Relaxed);
    let imap_port = serve_imap(imap).await;
    let smtp_port = serve_smtp(smtp).await;
    let platform = EmailPlatform::new(config(imap_port, smtp_port));
    assert!(!platform.connect().await.unwrap());
    let (code, _, retryable) = platform.fatal_error().unwrap();
    assert_eq!(code, "email_auth_error");
    assert!(!retryable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_polls_and_disconnects_cleanly() {
    let _guard = ENV_LOCK.lock().await;
    let imap = Arc::new(FakeImap::default());
    let smtp = Arc::new(FakeSmtp::default());
    let imap_port = serve_imap(imap.clone()).await;
    let smtp_port = serve_smtp(smtp).await;
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(profile.path().join(".env"), "EMAIL_ALLOW_ALL_USERS=true\n").unwrap();
    hermes_config::credentials::activate(profile.path());
    let mut cfg = config(imap_port, smtp_port);
    cfg.profile = Some(profile.path().to_path_buf());
    let platform = Arc::new(EmailPlatform::new(cfg));
    assert!(platform.connect().await.unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn({
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        async move {
            let _ = platform.listen(tx, shutdown).await;
        }
    });
    imap.mails.lock().unwrap().push(FakeMail {
        uid: "10".to_owned(),
        raw: raw_plain(
            "Alice <alice@example.com>",
            "Polled",
            "<poll@example.com>",
            Some("mx.bot.test; dmarc=pass header.from=example.com"),
            "poll body",
        ),
    });
    let event = tokio::time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(event.text.contains("poll body"));
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    platform.disconnect().await.unwrap();
}

#[test]
fn registry_entry_and_settings_parse_email_sms_webhook() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    for name in ["email", "sms", "webhook"] {
        assert!(registry.is_registered(name), "{name}");
    }
    assert_eq!(registry.get("email").unwrap().authz, authz_names());
    let config = json!({
        "gateway": {"email": {"address": "short@example.com"}, "sms": {"from_number": "+1555"}},
        "platforms": {
            "email": {"enabled": true},
            "sms": {"enabled": true},
            "webhook": {"enabled": true, "secret": "abc", "port": 9001}
        }
    });
    let settings = crate::settings::GatewaySettings::from_config(&config, &|_| None);
    assert!(settings.platform("email").unwrap().enabled);
    assert_eq!(
        settings.platform("email").unwrap().extra["address"],
        json!("short@example.com")
    );
    assert_eq!(
        settings.platform("sms").unwrap().extra["from_number"],
        json!("+1555")
    );
    let webhook = settings.platform("webhook").unwrap();
    assert!(webhook.enabled);
    assert_eq!(webhook.extra["secret"], json!("abc"));
    assert_eq!(webhook.extra["port"], json!(9001));
}

#[test]
fn rfc2231_encoded_words_charsets_and_nested_multipart() {
    use encoding_rs::GBK;
    let (_, params) = parse_parameters("attachment; filename*=utf-8''%E4%BD%A0%E5%A5%BD.txt");
    assert_eq!(params.get("filename").map(String::as_str), Some("你好.txt"));
    let (_, continued) =
        parse_parameters("attachment; filename*0*=utf-8''%E4%BD%A0; filename*1*=%E5%A5%BD.txt");
    assert_eq!(
        continued.get("filename").map(String::as_str),
        Some("你好.txt")
    );
    let (_, plain_cont) =
        parse_parameters("attachment; filename*0=\"part-\"; filename*1=\"two.txt\"");
    assert_eq!(
        plain_cont.get("filename").map(String::as_str),
        Some("part-two.txt")
    );
    let (_, words) = parse_parameters("attachment; filename=\"=?utf-8?B?5L2g5aW9LnR4dA==?=\"");
    assert_eq!(
        decode_header_value(words.get("filename").map(String::as_str).unwrap()),
        "你好.txt"
    );
    let gbk = base64_encode(&[0xC4, 0xE3, 0xBA, 0xC3]);
    assert_eq!(decode_header_value(&format!("=?gbk?B?{gbk}?=")), "你好");
    assert_eq!(decode_header_value("=?unknown-8bit?B?SGVsbG8=?="), "Hello");
    assert!(decode_charset("你好".as_bytes(), "unknown-8bit", true) == "你好");
    let (gbk_bytes, _, _) = GBK.encode("你好");
    assert_eq!(decode_charset(&gbk_bytes, "gb2312", true), "你好");
    assert_eq!(decode_charset(b"Hello", "not-a-codec-!!", true), "Hello");

    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let mut raw = Vec::new();
    raw.extend_from_slice(
        b"Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n\
--outer\r\n\
Content-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n\
--inner\r\n\
Content-Type: text/plain; charset=gb2312\r\n\
Content-Transfer-Encoding: 8bit\r\n\r\n",
    );
    raw.extend_from_slice(&gbk_bytes);
    raw.extend_from_slice(
        b"\r\n--inner\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n<p>HTML fallback</p>\r\n\
--inner--\r\n\
--outer\r\n\
Content-Type: multipart/related; boundary=\"deep\"\r\n\r\n\
--deep\r\n\
Content-Type: application/pdf\r\n\
Content-Disposition: attachment; filename*=utf-8''%E6%96%87%E4%BB%B6.pdf\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
JVBERi0xLjQ=\r\n\
--deep--\r\n\
--outer--\r\n",
    );
    let (headers_raw, body_raw) = split_headers_body(&raw);
    let headers = parse_headers(headers_raw);
    assert_eq!(extract_text_from_entity(&headers, body_raw), "你好");
    let attachments = extract_attachments(&headers, body_raw, false, Some(profile));
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].filename, "文件.pdf");
    assert_eq!(attachments[0].media_type, "application/pdf");
    assert_eq!(std::fs::read(&attachments[0].path).unwrap(), b"%PDF-1.4");

    // Outbound non-ASCII attachment filenames use RFC 2231 too.
    let message = build_message_with_charset(
        "hermes@bot.test",
        "to@example.org",
        "s",
        "b",
        "<m@bot.test>",
        "date",
        None,
        &[("文件.pdf".to_owned(), b"%PDF".to_vec())],
        OutboundCharset::Utf8,
    );
    assert!(
        message.contains("filename*=utf-8''%E6%96%87%E4%BB%B6.pdf"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_failure_notifies_fatal_handler_and_reconnect_restores_seen_snapshot() {
    let _guard = ENV_LOCK.lock().await;
    let imap = Arc::new(FakeImap::default());
    let smtp = Arc::new(FakeSmtp::default());
    let imap_port = serve_imap(imap.clone()).await;
    let smtp_port = serve_smtp(smtp.clone()).await;
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(profile.path().join(".env"), "EMAIL_ALLOW_ALL_USERS=true\n").unwrap();
    hermes_config::credentials::activate(profile.path());
    let mut cfg = config(imap_port, smtp_port);
    cfg.profile = Some(profile.path().to_path_buf());

    let first = Arc::new(EmailPlatform::new(cfg.clone()));
    imap.mails.lock().unwrap().push(FakeMail {
        uid: "1".to_owned(),
        raw: raw_plain(
            "Alice <alice@example.com>",
            "Old",
            "<old@example.com>",
            Some("mx.bot.test; dmarc=pass header.from=example.com"),
            "old body",
        ),
    });
    imap.mails.lock().unwrap().push(FakeMail {
        uid: "2".to_owned(),
        raw: raw_plain(
            "Alice <alice@example.com>",
            "Old two",
            "<old2@example.com>",
            Some("mx.bot.test; dmarc=pass header.from=example.com"),
            "old body two",
        ),
    });
    assert!(first.connect().await.unwrap());
    // New mail arrived during the outage; a fresh adapter reconnecting must not mark it seen.
    imap.mails.lock().unwrap().push(FakeMail {
        uid: "3".to_owned(),
        raw: raw_plain(
            "Alice <alice@example.com>",
            "During outage",
            "<outage@example.com>",
            Some("mx.bot.test; dmarc=pass header.from=example.com"),
            "new body",
        ),
    });
    let second = Arc::new(EmailPlatform::new(cfg));
    assert!(second.connect_with_reconnect(true).await.unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    assert_eq!(second.poll_once(&tx).await.unwrap(), 1);
    let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.source.chat_id, "alice@example.com");
    assert!(event.text.contains("During outage"));

    let notified: Arc<Mutex<Vec<FatalErrorInfo>>> = Arc::new(Mutex::new(Vec::new()));
    let notified_clone = Arc::clone(&notified);
    second.set_fatal_error_handler(Arc::new(move |info| {
        let notified = Arc::clone(&notified_clone);
        Box::pin(async move {
            notified.lock().unwrap().push(info);
        })
    }));
    imap.fail_unseen.store(true, Ordering::Relaxed);
    assert!(second.poll_once(&tx).await.is_err());
    let events = notified.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].code, "email_imap_fetch_failed");
    assert!(events[0].retryable);
    assert_eq!(
        second.fatal_error().map(|(code, _, _)| code).as_deref(),
        Some("email_imap_fetch_failed")
    );
    imap.fail_unseen.store(false, Ordering::Relaxed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_multiple_images_attaches_locals_links_urls_in_one_email() {
    let imap = Arc::new(FakeImap::default());
    let smtp = Arc::new(FakeSmtp::default());
    let imap_port = serve_imap(imap).await;
    let smtp_port = serve_smtp(smtp.clone()).await;
    let platform = EmailPlatform::new(config(imap_port, smtp_port));
    let temp = tempfile::tempdir().unwrap();
    let one = temp.path().join("one.png");
    let two = temp.path().join("two.png");
    std::fs::write(&one, b"png-one").unwrap();
    std::fs::write(&two, b"png-two").unwrap();
    let images = vec![
        (
            format!("file://{}", one.to_string_lossy()),
            "first".to_owned(),
        ),
        (
            "https://example.test/remote.png".to_owned(),
            "remote".to_owned(),
        ),
        (
            format!("file://{}", two.to_string_lossy()),
            "second".to_owned(),
        ),
    ];
    let result = crate::platform::Platform::send_multiple_images(
        &platform,
        "alice@example.com",
        &images,
        None,
    )
    .await;
    assert!(result.success, "{:?}", result.error);
    let messages = smtp.messages.lock().unwrap().clone();
    assert_eq!(messages.len(), 1);
    let mail = &messages[0];
    assert_eq!(mail.to, "alice@example.com");
    assert!(mail.data.contains("multipart/mixed"));
    assert!(mail.data.contains("filename=\"one.png\""));
    assert!(mail.data.contains("filename=\"two.png\""));
    let (headers_raw, body_raw) = split_headers_body(mail.data.as_bytes());
    let headers = parse_headers(headers_raw);
    let text = extract_text_from_entity(&headers, body_raw);
    assert!(text.contains("first"));
    assert!(text.contains("Image: https://example.test/remote.png"));
    assert!(text.contains("remote"));
    assert!(text.contains("second"));

    let empty =
        crate::platform::Platform::send_multiple_images(&platform, "alice@example.com", &[], None)
            .await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imap_id_negotiation_follows_capability_advertisement() {
    for (mode, expect_id) in [
        (FakeImapIdMode::Absent, false),
        (FakeImapIdMode::Accept, true),
        (FakeImapIdMode::Reject, true),
    ] {
        let imap = Arc::new(FakeImap::default());
        *imap.id_mode.lock().unwrap() = mode;
        let smtp = Arc::new(FakeSmtp::default());
        let imap_port = serve_imap(imap.clone()).await;
        let smtp_port = serve_smtp(smtp).await;
        let platform = EmailPlatform::new(config(imap_port, smtp_port));
        assert!(platform.connect().await.unwrap());
        let commands = imap.commands.lock().unwrap().clone();
        let position = |name: &str| commands.iter().position(|command| command == name);
        let login = position("LOGIN").unwrap();
        let select = position("SELECT").unwrap();
        let uid = position("UID").unwrap();
        assert!(login < select && select <= uid, "{commands:?}");
        if expect_id {
            let id = position("ID").expect("ID sent when advertised");
            assert!(login < id && id < select, "{commands:?}");
            assert_eq!(
                commands
                    .iter()
                    .filter(|command| command.as_str() == "ID")
                    .count(),
                1
            );
        } else {
            assert!(
                !commands.iter().any(|command| command == "ID"),
                "{commands:?}"
            );
        }
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.as_str() == "CAPABILITY")
                .count(),
            1
        );
    }
}

#[test]
fn outbound_charset_transcodes_cjk_to_gb18030_and_round_trips() {
    let message = build_message_with_charset(
        "hermes@bot.test",
        "to@example.org",
        "主题",
        "你好世界",
        "<m@bot.test>",
        "date",
        None,
        &[],
        OutboundCharset::Auto,
    );
    assert!(message.contains("charset=gb18030"), "{message}");
    assert!(message.contains("Subject: =?gb18030?B?"), "{message}");
    let (headers_raw, body_raw) = split_headers_body(message.as_bytes());
    let headers = parse_headers(headers_raw);
    assert_eq!(
        decode_header_value(header_first(&headers, "subject")),
        "主题"
    );
    assert_eq!(
        extract_text_from_entity(&headers, body_raw).trim(),
        "你好世界"
    );

    let utf8 = build_message_with_charset(
        "hermes@bot.test",
        "to@example.org",
        "主题",
        "你好世界",
        "<m@bot.test>",
        "date",
        None,
        &[],
        OutboundCharset::Utf8,
    );
    assert!(utf8.contains("charset=utf-8"), "{utf8}");
    let (headers_raw, body_raw) = split_headers_body(utf8.as_bytes());
    let headers = parse_headers(headers_raw);
    assert_eq!(
        extract_text_from_entity(&headers, body_raw).trim(),
        "你好世界"
    );

    // Emoji-only bodies stay UTF-8 under Auto (no CJK present); forcing GB18030 transcodes them
    // losslessly through GB18030's four-byte ranges and round-trips.
    let auto_emoji = build_message_with_charset(
        "hermes@bot.test",
        "to@example.org",
        "emoji",
        "hi 😀",
        "<m@bot.test>",
        "date",
        None,
        &[],
        OutboundCharset::Auto,
    );
    assert!(auto_emoji.contains("charset=utf-8"), "{auto_emoji}");
    let emoji = build_message_with_charset(
        "hermes@bot.test",
        "to@example.org",
        "emoji",
        "hi 😀",
        "<m@bot.test>",
        "date",
        None,
        &[],
        OutboundCharset::Gb18030,
    );
    assert!(emoji.contains("charset=gb18030"), "{emoji}");
    let (headers_raw, body_raw) = split_headers_body(emoji.as_bytes());
    let headers = parse_headers(headers_raw);
    assert_eq!(extract_text_from_entity(&headers, body_raw).trim(), "hi 😀");

    assert_eq!(
        OutboundCharset::parse("GBK", OutboundCharset::Auto),
        OutboundCharset::Gb18030
    );
    assert_eq!(
        OutboundCharset::parse("auto", OutboundCharset::Utf8),
        OutboundCharset::Auto
    );
    let parsed = EmailConfig::from_extra(
        &BTreeMap::from([("outbound_charset".to_owned(), json!("gb18030"))]),
        &|_| None,
    );
    assert_eq!(parsed.outbound_charset, OutboundCharset::Gb18030);

    let reconnect = EmailConfig::from_extra(
        &BTreeMap::from([
            ("reconnect_initial_secs".to_owned(), json!(5)),
            ("reconnect_max_secs".to_owned(), json!(20)),
            ("reconnect_attention_after_secs".to_owned(), json!(9)),
        ]),
        &|_| None,
    );
    assert_eq!(reconnect.reconnect_initial_secs, 5);
    assert_eq!(reconnect.reconnect_max_secs, 20);
    assert_eq!(reconnect.reconnect_attention_after_secs, 9);
}

#[test]
fn attached_rfc822_message_rendered_and_nested_attachments_extracted() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let raw = b"Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n\
--outer\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Outer body\r\n\
--outer\r\n\
Content-Type: message/rfc822\r\n\
Content-Disposition: attachment; filename=\"forwarded.eml\"\r\n\r\n\
From: Bob <bob@example.org>\r\n\
Subject: Forwarded subject\r\n\
Date: Tue, 2 Jan 2026 00:00:00 +0000\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"inner\"\r\n\r\n\
--inner\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Nested body text\r\n\
--inner\r\n\
Content-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=\"nested.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
JVBERi0xLjQ=\r\n\
--inner--\r\n\
--outer--\r\n";
    let (headers_raw, body_raw) = split_headers_body(raw);
    let headers = parse_headers(headers_raw);
    assert_eq!(
        extract_text_from_entity(&headers, body_raw).trim(),
        "Outer body"
    );
    let attachments = extract_attachments(&headers, body_raw, false, Some(profile));
    assert_eq!(attachments.len(), 2, "{attachments:?}");
    let message = attachments
        .iter()
        .find(|attachment| attachment.media_type == "message/rfc822")
        .unwrap();
    assert_eq!(message.filename, "forwarded.eml");
    assert_eq!(message.kind, MessageType::Document);
    let rendered = std::fs::read_to_string(&message.path).unwrap();
    assert!(rendered.contains("[Attached message]"), "{rendered}");
    assert!(
        rendered.contains("From: Bob <bob@example.org>"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Subject: Forwarded subject"),
        "{rendered}"
    );
    assert!(rendered.contains("Nested body text"), "{rendered}");
    let nested = attachments
        .iter()
        .find(|attachment| attachment.filename == "nested.pdf")
        .unwrap();
    assert_eq!(std::fs::read(&nested.path).unwrap(), b"%PDF-1.4");

    // A subject-derived filename is used when the outer part has none.
    let unnamed = b"Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
--b\r\n\
Content-Type: message/rfc822\r\n\r\n\
From: Carol <carol@example.org>\r\n\
Subject: Quarterly report\r\n\
Content-Type: text/plain\r\n\r\n\
Report body\r\n\
--b--\r\n";
    let (headers_raw, body_raw) = split_headers_body(unnamed);
    let attachments =
        extract_attachments(&parse_headers(headers_raw), body_raw, false, Some(profile));
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].filename, "Quarterly report.txt");

    // skip_attachments still drops attached messages too.
    let skipped = extract_attachments(&parse_headers(headers_raw), body_raw, true, Some(profile));
    assert!(skipped.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile_less_attachment_cache_uses_active_root() {
    let _guard = ENV_LOCK.lock().await;
    let directory = tempfile::tempdir().unwrap();
    hermes_config::credentials::activate(directory.path());
    let raw = b"Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n\
--outer\r\n\
Content-Type: text/plain\r\n\r\n\
Body\r\n\
--outer\r\n\
Content-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=\"file.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
JVBERg==\r\n\
--outer--\r\n";
    let (headers_raw, body_raw) = split_headers_body(raw);
    let attachments = extract_attachments(&parse_headers(headers_raw), body_raw, false, None);
    assert_eq!(attachments.len(), 1);
    assert!(
        Path::new(&attachments[0].path).starts_with(directory.path()),
        "{}",
        attachments[0].path
    );
    assert_eq!(std::fs::read(&attachments[0].path).unwrap(), b"%PDF");
}

#[tokio::test]
async fn pairing_and_unknown_sender_behavior_admit_gated_senders() {
    let _guard = ENV_LOCK.lock().await;
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join(".env"), "\n").unwrap();
    hermes_config::credentials::activate(directory.path());
    let store = PairingStore::open(directory.path(), None).unwrap();
    let code = store
        .generate_code("email", "alice@example.com", "Alice")
        .unwrap()
        .unwrap();
    assert!(store.approve_code("email", &code).unwrap().is_some());

    let base = EmailConfig {
        address: "hermes@bot.test".to_owned(),
        password: "pw".to_owned(),
        ..EmailConfig::default()
    };
    let platform = EmailPlatform::new(base.clone()).with_pairing_store(store);
    assert!(platform.sender_accepted(&candidate("alice@example.com", true)));
    assert!(!platform.sender_accepted(&candidate("alice@example.com", false)));
    assert!(!platform.sender_accepted(&candidate("stranger@example.org", true)));

    // `unauthorized_dm_behavior: pair` lets unknown authenticated senders reach the router so it
    // can issue a pairing code; unauthenticated From headers stay dropped.
    let mut extra = BTreeMap::new();
    extra.insert("unauthorized_dm_behavior".into(), json!("pair"));
    let pairing = EmailConfig {
        answers_unknown_senders: true,
        ..base.clone()
    };
    let platform = EmailPlatform::new(pairing);
    assert!(platform.sender_accepted(&candidate("stranger@example.org", true)));
    assert!(!platform.sender_accepted(&candidate("stranger@example.org", false)));
    assert!(!platform.sender_accepted(&candidate("hermes@bot.test", true)));
    let parsed = EmailConfig::from_extra(&extra, &|_| None);
    assert!(parsed.answers_unknown_senders);
}

#[test]
fn reconnect_watcher_backoff_and_attention_escalation_with_fake_clock() {
    let mut watcher = ReconnectWatcher::new(30, 300, 100);
    let first = watcher.record_failure(0.0);
    assert_eq!(first.delay_secs, 30);
    assert_eq!(first.attempt, 1);
    assert!(!first.needs_attention);
    assert_eq!(watcher.record_failure(1.0).delay_secs, 60);
    assert_eq!(watcher.record_failure(2.0).delay_secs, 120);
    assert_eq!(watcher.record_failure(3.0).delay_secs, 240);
    assert_eq!(watcher.record_failure(4.0).delay_secs, 300);
    let attention = watcher.record_failure(101.0);
    assert_eq!(attention.delay_secs, 300);
    assert_eq!(attention.attempt, 6);
    assert!(attention.needs_attention);
    let after = watcher.record_failure(200.0);
    assert!(
        !after.needs_attention,
        "attention escalates once per outage"
    );
    watcher.record_success();
    assert_eq!(watcher.attempt(), 0);
    let reset = watcher.record_failure(500.0);
    assert_eq!(reset.delay_secs, 30);
    assert!(!reset.needs_attention);

    // zero attention threshold disables escalation
    let mut disabled = ReconnectWatcher::new(10, 20, 0);
    for second in 0..10 {
        assert!(
            !disabled
                .record_failure(second as f64 * 100.0)
                .needs_attention
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smtp_ipv4_fallback_seam_connects_when_primary_fails() {
    let smtp = Arc::new(FakeSmtp::default());
    let smtp_port = serve_smtp(smtp.clone()).await;
    let cfg = config(1, smtp_port);
    let client =
        SmtpClient::connect_smtp_with(&cfg, || async { anyhow::bail!("simulated IPv6 timeout") })
            .await
            .unwrap();
    client.quit().await;
    // Also check the IPv4-only path resolves the loopback IPv4 address for `localhost`.
    let stream = LineStream::connect_ipv4("localhost", smtp_port, MailSecurity::Plain, false)
        .await
        .unwrap();
    drop(stream);
}
