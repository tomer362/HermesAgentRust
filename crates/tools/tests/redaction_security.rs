#![forbid(unsafe_code)]

use std::sync::Arc;

use hermes_tools::read_file as read_file_tool;
use hermes_tools::redact::{
    REDACTION_UNAVAILABLE, RedactOptions, is_env_dump_command, is_secret_file_path,
    redact_debug_support_text, redact_derived_text, redact_file_text, redact_for_egress,
    redact_log_urls, redact_sensitive_text, redact_sensitive_text_full,
    redact_sensitive_text_options, redact_terminal_output,
};
use hermes_tools::workspace::Workspace;
use serde_json::{Value, json};

fn redact(text: &str) -> String {
    redact_sensitive_text(text, true)
}

#[test]
fn weak_json_keys_keep_noncredential_scalars_while_strong_names_mask() {
    for text in [
        "IDENTITY_TOKEN=\"bailu\"",
        "--override-tensor per_layer_token_embd.weight=CPU",
        "runtime.token=\"local\"",
        "{\"token\": \"CPU\"}",
        "token: CPU",
        "KEYBOARD=notsecret",
        "PASSAGE=notsecret",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }
    for (text, secret) in [
        ("PASSWORD=hunter2", "hunter2"),
        ("SECRET_TOKEN=bailu", "bailu"),
        ("id_token=local", "local"),
        ("CUSTOM_TOKEN=opaqueValue123456789", "opaqueValue123456789"),
        (
            "{\"token\": \"opaqueValue123456789\"}",
            "opaqueValue123456789",
        ),
        ("{\"key_material\": \"CPU\"}", "CPU"),
        ("{\"bearer\": \"local\"}", "local"),
        ("FAL_KEY=sk-abc123def456", "abc123def456"),
        ("MYSQL_PASS=ghi789", "ghi789"),
        ("DB_PW=jkl012", "jkl012"),
        (
            "openai_key=xyzzyplugh1234567890abcd",
            "xyzzyplugh1234567890abcd",
        ),
        ("export SECRET_TOKEN=mypassword", "mypassword"),
        (
            "AWS_SECRET_ACCESS_KEY=/wJalrXUtnFEMIK7MDENG/bPxRfiCYEXAMPLEKEY",
            "wJalrXUtnFEMIK7MDENG",
        ),
        (
            "API_SECRET=$argon2id$v=19$m=65536,t=3,p=4$c29tZXNhbHQ$aGFzaHZhbHVl",
            "aGFzaHZhbHVl",
        ),
        (
            "SESSION_SECRET=/8f3kd9sKd0alsKDJ2mfkeisl3kdMc9dksla",
            "8f3kd9sKd0alsKDJ2mfkeisl3kdMc9dksla",
        ),
        (
            "API_SECRET=~wJalrXUtnFEMIK7MDENG/bPxRfiCYEXAMPLEKEY",
            "wJalrXUtnFEMIK7MDENG",
        ),
    ] {
        assert!(!redact(text).contains(secret), "{text} -> {}", redact(text));
    }
    for text in [
        "SSH_AUTH_SOCK=$HOME/.ssh/agent.sock",
        "SSH_AUTH_SOCK=$XDG_RUNTIME_DIR/ssh-agent.$USER.sock",
        "SSH_AUTH_SOCK=/run/user/$UID/keyring/ssh",
        "export SSH_AUTH_SOCK=$(gpgconf --list-dirs agent-ssh-socket)",
        "DOCKER_AUTH_CONFIG=/home/u/.docker",
        "DOCKER_AUTH_CONFIG=/home/u/.docker/MyProject2024Build.d/config.json",
        "MY_KEY_PATH=~/.ssh/id_rsa",
        "SECRET_DIR=/etc",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }
    let text = "export SECRET_TOKEN=mypassword";
    let out = redact(text);
    assert!(out.starts_with("export "), "{out}");
    assert!(out.contains("SECRET_TOKEN="), "{out}");
    assert!(!out.contains("mypassword"), "{out}");
}

#[test]
fn dotted_config_assignments_and_json_nested_strings() {
    let text = "server.port=8080\nspring.datasource.username=admin\nspring.datasource.password=Sup3rS3cret!\nlogging.level.root=INFO";
    let out = redact(text);
    assert!(!out.contains("Sup3rS3cret!"), "{out}");
    assert!(out.contains("server.port=8080"), "{out}");
    assert!(out.contains("username=admin"), "{out}");
    assert_eq!(
        redact("I have password=foo and other things"),
        "I have password=foo and other things"
    );
    let line = format!("{}.password=Sup3rS3cret!", vec!["seg"; 50].join("."));
    let out = redact(&line);
    assert!(!out.contains("Sup3rS3cret!"), "{out}");
    assert!(out.contains(".password="), "{out}");
    let dotted = format!("{}.token end", vec!["segment"; 100].join("."));
    assert_eq!(redact(&dotted), dotted);
    let yaml = "spring.datasource.password: hunter2";
    assert!(!redact(yaml).contains("hunter2"));

    // A JSON-encoded string inside JSON (two layers of escapes) stays valid and masks the key.
    let key = "Ab8RN6Jx2kq9Zs0VwT4yLm3PbQe7HcUfGdA1nX5oIr";
    let inner = serde_json::json!({"api_key": key, "token": "CPU", "model": "gemini"}).to_string();
    let outer = serde_json::json!({"output": inner}).to_string();
    let deeper = serde_json::json!({"output": outer}).to_string();
    for depth in [1usize, 2usize] {
        let text = if depth == 1 {
            outer.clone()
        } else {
            deeper.clone()
        };
        let result = redact(&text);
        assert!(!result.contains(key), "depth {depth}: {result}");
        let mut value: Value = serde_json::from_str(&result).unwrap();
        for _ in 0..depth {
            let output = value["output"].as_str().unwrap().to_owned();
            value = serde_json::from_str(&output).unwrap();
        }
        assert_eq!(value["model"], "gemini");
        assert_eq!(value["token"], "CPU");
    }
}

#[test]
fn bare_authorization_scheme_words_and_header_json_shapes() {
    for text in [
        "    \"authorization: bearer \",",
        "    \"authorization: bot \",",
        "Authorization: Basic",
        "proxy-authorization: token",
        "Send the `Authorization: Bearer` header.",
        "(Proxy-Authorization: Basic)",
        "Authorization: Token;",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }
    for header in [
        "Authorization: Bearer ",
        "Authorization: Bot ",
        "Authorization: ",
        "Authorization: token:",
    ] {
        let credential = "opaqueCred3ntialValue0123456789";
        let out = redact(&format!("curl -H \"{header}{credential}\""));
        assert!(!out.contains(credential), "{out}");
        assert_eq!(out.matches('"').count(), 2, "{out}");
    }
    let secret = "opaque-session-secret-1234567890";
    for name in [
        "x-api-key",
        "X-Goog-Api-Key",
        "apikey",
        "Cookie",
        "Set-Cookie",
    ] {
        for value in [
            "abcd=\"opaque-session-secret-1234567890\"; Path=/".to_owned(),
            "s=short\"value".to_owned(),
            "opaque\\\\session\\\\credential1234567890".to_owned(),
        ] {
            let payload =
                serde_json::json!({"headers": {name: value}, "model": "example", "messages": []});
            let serialized = payload.to_string();
            let redacted = redact(&serialized);
            let restored: Value = serde_json::from_str(&redacted).unwrap();
            assert_ne!(
                restored["headers"][name], payload["headers"][name],
                "{name}: {redacted}"
            );
            assert!(
                !restored["headers"][name].as_str().unwrap().contains(secret),
                "{redacted}"
            );
            assert_eq!(restored["model"], "example");
            let file = redact_sensitive_text_options(&serialized, true, false, true, true, false);
            let file_restored: Value = serde_json::from_str(&file).unwrap();
            assert!(
                file_restored["headers"][name]
                    .as_str()
                    .unwrap()
                    .starts_with("«redacted"),
                "{name}: {file}"
            );
            assert_eq!(
                redact_sensitive_text_options(&serialized, true, true, false, false, false),
                serialized
            );
        }
        if !name.to_lowercase().contains("cookie") {
            let slash_key =
                serde_json::json!({name: "/abcdef0123456789abcdef0123456789"}).to_string();
            assert!(
                !redact(&slash_key).contains("0123456789abcdef0123"),
                "{slash_key}"
            );
        }
        let vendor = serde_json::json!({name: format!("ghp_{}", "A1b2C3d4".repeat(5))}).to_string();
        let file = redact_sensitive_text_options(&vendor, true, false, true, true, false);
        assert!(file.contains("«redacted:ghp_"), "{file}");
    }
    let value = "sid=opaque-session-secret-1234567890; second=another-credential";
    for name in ["Cookie", "sEt-CoOkIe", "x-api-key"] {
        let raw = format!("{name}: {value}\nX-Trace: unchanged");
        assert_eq!(redact(&raw), format!("{name}: ***\nX-Trace: unchanged"));
        for flag in ["-H", "--header"] {
            for quote in ["'", "\""] {
                let command =
                    format!("curl {flag} {quote}{name}: {value}{quote} https://example.com/path");
                let output = redact(&command);
                assert!(output.contains(&format!("{name}: ***")), "{output}");
                assert!(output.contains("https://example.com/path"), "{output}");
            }
        }
    }
    for benign in [
        "the cookie: is a browser feature",
        "Cookie.set(\"name\", value)",
    ] {
        assert_eq!(redact(benign), benign);
    }
    for scheme in ["Bearer", "BEARER", "bEaReR"] {
        let token = format!("Opaque{}", "9".repeat(20));
        let out = redact_for_egress(&format!("token: {scheme} {token}"), false, false);
        assert!(!out.contains(&token), "{out}");
    }
}

#[test]
fn extra_upstream_redaction_shapes_and_protected_instruction_patterns() {
    let dotted_sk = "sk-sp-ABCDEFGH1234567890.abcdefgh1234567890_XYZ-0987654321".to_owned();
    let multi_dot_sk = "sk-ws-H.EEPXREE.pFau.MEUCIQC6UnD-jj2aABCDEFGHIJKLMNOP".to_owned();
    let zhipu = "50aaed1234567890abcdef1234567890.ZpSh99AbCdEfGh12".to_owned();
    let yaml = format!(
        "a:\n  api_key: {dotted_sk}\nb:\n  api_key: {zhipu}\nc:\n  api_key: {multi_dot_sk}\n"
    );
    for secret_tail in ["abcdefgh1234567890_XYZ", "ZpSh99", "MEUCIQC6UnD", "EEPXREE"] {
        assert!(
            !redact(&yaml).contains(secret_tail),
            "{secret_tail} -> {}",
            redact(&yaml)
        );
        let read = redact_sensitive_text_options(&yaml, false, false, true, false, false);
        assert!(!read.contains(secret_tail), "{secret_tail} -> {read}");
    }
    let benign = "blob 0123456789abcdef0123456789abcdef.png\ngit bundle create 0123456789abcdef0123456789abcdef01234567.bundle\n/cache/0123456789abcdef0123456789abcdef.sqlite3\nsk-short sk-abc.def\n";
    assert_eq!(redact(benign), benign);
    assert_eq!(redact("sk-pro...EFGH"), "sk-pro...EFGH");
    for token in [
        format!("ctx7sk-{}", "0".repeat(36)),
        format!("am_{}", "0123456789abcdef".repeat(2)),
        format!("am_org_{}", "Zq7k".repeat(6)),
        format!("glpat-{}", "Zx9AbCdEfGhIjKlMnOpQ"),
        format!(
            "glc_{}==",
            "eyJvIjoiMTIzNDU2IiwibiI6InN0YWNrLXRva2VuIiwiayI6Ilo3cTRMbTlYYzJWYjVOdzgifQ"
        ),
        format!("xoxb-{}-{}", "0".repeat(12), "a".repeat(14)),
    ] {
        assert!(
            !redact(&format!("leaked {token} in output")).contains(&token),
            "{token}"
        );
    }
    for benign in [
        "the glossary explains context7 keys",
        "ctx7sk-short",
        "schema.am_example_identifier_123",
        "path/to/am_monthly_report.sql",
        "glpat-short",
        "myglpat-AbCdEfGhIjKlMnOpQrSt",
        "glsa_short",
        "glc_config_loader",
        "src/glc_renderer/backend/opengl/shaders/main.frag",
    ] {
        assert_eq!(redact(benign), benign, "{benign}");
    }
    let refresh = "1//0gLx7z_P2mX9vLk4n-Rt8wYb1cDf6gHj3sA0qWeRtYuIoP";
    for separator in ["-", "_"] {
        let text = format!("msg='log{separator}{refresh}'");
        assert!(!redact(&text).contains(&refresh[8..]), "{text}");
    }
    for split in ["\x1b", "\u{200b}"] {
        let token = format!("{}{split}{}", &refresh[..8], &refresh[8..]);
        assert!(!redact(&format!("token {token} end")).contains(&refresh[8..]));
    }
    let quoted = format!("api_key: \"{}\"", "q7Zr4Lm9Xc2Vb5Nw8Kd3Hf6J");
    assert!(!redact(&quoted).contains("q7Zr4Lm9Xc2Vb5Nw8Kd3Hf6J"));
    for unchanged in [
        "api_key: \"<your key>\"",
        "api_key: \"${API_KEY}\"",
        "password: \"\"",
        "Secretary: \"J. Smith\"",
        "api_key: 'process.env.OPENAI_API_KEY'",
    ] {
        assert_eq!(redact(unchanged), unchanged, "{unchanged}");
    }
    let curl = "curl -H \"Authorization: Bearer sk-abcdef1234567890\"";
    let out = redact(curl);
    assert!(!out.contains("sk-abcdef1234567890"), "{out}");
    assert_eq!(out.matches('"').count(), 2, "{out}");
    assert!(out.ends_with('"'), "{out}");
}

#[test]
fn protected_instruction_extra_patterns_are_checked_with_folding() {
    let temporary = tempfile::tempdir().unwrap();
    let profile = temporary.path();
    assert!(
        hermes_tools::write_file::protected_instruction_refusal(profile, "rules.mdc").is_none()
    );
    std::fs::write(
        profile.join("config.yaml"),
        "security:\n  protected_instruction_extra_patterns: [\"*.mdc\", \"Große.md\"]\n",
    )
    .unwrap();
    assert!(
        hermes_tools::write_file::protected_instruction_refusal(profile, "rules.mdc")
            .unwrap()
            .contains("protected instruction")
    );
    assert!(
        hermes_tools::write_file::protected_instruction_refusal(profile, "sub/GRo\u{00df}e.md")
            .is_some()
    );
    assert!(hermes_tools::write_file::protected_instruction_refusal(profile, "notes.md").is_none());

    std::fs::write(
        profile.join("config.yaml"),
        "security:\n  protected_instruction_files: false\n  protected_instruction_extra_patterns: [\"*.mdc\"]\n",
    )
    .unwrap();
    assert!(
        hermes_tools::write_file::protected_instruction_refusal(profile, "rules.mdc").is_none()
    );
}

#[test]
fn control_split_tokens_including_newline_and_env_dump_boundaries() {
    let tok = "ghp_abcdef1234567890ABCDEF1234567890abcdef";
    for split in ["\n", "\x1b", "\u{200b}"] {
        let text = format!("{}{split}{}", &tok[..10], &tok[10..]);
        let result = redact(&text);
        assert!(!result.contains(&tok[10..]), "{split:?} -> {result}");
    }
    let tok = format!("ghp_{}", "F".repeat(29));
    let text = format!("text: Token: {tok}\nbutton [ref=e3]: Copy\n");
    let result = redact(&text);
    assert!(!result.contains(&"F".repeat(20)), "{result}");
    assert!(
        result.contains("button") && result.contains("ref=e3"),
        "{result}"
    );
    let env_dump = "HOME=/home/user\nELEVENLABS_API_KEY=sk_abc123def456ghi789jkl\nEXA_API_KEY=exa_XY789abcdef01234\nSHELL=/bin/bash\n";
    let result = redact(env_dump);
    assert!(result.contains("HOME=/home/user"), "{result}");
    assert!(result.contains("SHELL=/bin/bash"), "{result}");
    assert!(!result.contains("abc123def456ghi789jkl"), "{result}");
    assert!(!result.contains("XY789abcdef01234"), "{result}");
    let head = format!("sk-{}", "a".repeat(15));
    let tail = "b".repeat(25);
    let result = redact(&format!("{head}\x1b{tail}"));
    assert!(!result.contains(&tail), "{result}");
    assert!(!result.contains(&"a".repeat(12)), "{result}");
}

#[test]
fn masks_webapp_links_and_signal_phone_numbers_with_opt_out() {
    let credential = format!("Zq7_{}x9-", "k3Lm".repeat(9));
    let link = format!("http://127.0.0.1:9120/?profile=work#hermes-session={credential}");
    let out = redact_terminal_output(
        &format!("Open this link in your browser:\n  {link}\n"),
        Some("hermes webapp"),
        false,
    );
    assert!(!out.contains(&credential), "{out}");
    assert!(
        out.contains("http://127.0.0.1:9120/?profile=work#hermes-session="),
        "{out}"
    );
    let launch =
        format!("http://127.0.0.1:9120/webapp/launch#ticket={credential}&query=%3Fprofile%3Dwork");
    let out = redact_terminal_output(&launch, Some("hermes webapp --no-open"), false);
    assert!(!out.contains(&credential), "{out}");
    assert!(
        out.contains("http://127.0.0.1:9120/webapp/launch#ticket=")
            && out.contains("&query=%3Fprofile%3Dwork"),
        "{out}"
    );
    assert!(!redact(&launch).contains(&credential));
    let source = "target.hash = `hermes-session=${token}`\nconst FRAGMENT_KEY = 'hermes-session'\n";
    assert_eq!(
        redact_sensitive_text_options(source, false, true, false, false, false),
        source
    );

    for text in [
        "python-3.14.7+20260901-linux-x64",
        "torch==2.5.1+20260901.cu124",
        "2.0.0-rc+20260901123045",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }
    for text in [
        "call +4915123456789 now",
        "tel:+4915123456789",
        "(+15551234567)",
        "电话+8613812345678",
        "Телефон+79161234567",
        "é+4915123456789",
    ] {
        assert!(redact(text).contains("****"), "{text} -> {}", redact(text));
    }
    let kept = redact_sensitive_text_full(
        "call +4915123456789 now; key sk-proj-abcdefghijklmnopqrstuvwxyz",
        RedactOptions {
            force: true,
            keep_phone_numbers: true,
            ..RedactOptions::default()
        },
    );
    assert!(kept.contains("+4915123456789"), "{kept}");
    assert!(!kept.contains("abcdefghijklmnopqrstuvwxyz"), "{kept}");
}

#[test]
fn telegram_escape_boundaries_match_upstream_cases() {
    let token_body = "Qa_7-".repeat(7);
    let neighbor = format!("ghp_{}", "y".repeat(36));
    for left in [
        r"\n",
        r"\t",
        r"\r",
        r"\b",
        r"\f",
        r"\v",
        r"\x1b",
        r"\u0000",
        r"\u4ee4\u724c",
        r"\u0020",
        r"\U0001f600",
        "%0A",
        "%0a",
        "%09",
        "%20",
        "%3A",
        "https://example.invalid/?message=%0A",
    ] {
        for bot in ["", "bot"] {
            let token = format!("{bot}987654321:{token_body}");
            let payload = format!("{left}{token} {neighbor}");
            let result = redact(&payload);
            assert!(
                result.starts_with(&format!("{left}{bot}987654321:***")),
                "{left} {bot}: {result}"
            );
            assert!(!result.contains(&token_body), "{result}");
            assert!(!result.contains(&neighbor), "{result}");
        }
    }
    for message in ["\n", "\t", "凭据"] {
        let token = format!("987654321:{token_body}");
        let payload = json!({"message": format!("{message}{token}")}).to_string();
        let result = redact(&payload);
        let parsed: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(
            parsed["message"].as_str().unwrap(),
            format!("{message}987654321:***")
        );
    }
    for left in [
        r"\u0061", r"\u005f", r"\u0031", r"\u0661", r"\x41", "%41", "%5F", "%31",
    ] {
        let payload = format!("{left}987654321:q-{}", "z".repeat(32));
        assert_eq!(redact(&payload), payload, "{left}");
    }
    for left in [
        "",
        " ",
        "\n",
        "\t",
        "\0",
        "\x1b",
        "'",
        "\"",
        "(",
        "=",
        "/",
        ":",
        "令牌：",
        "令牌",
        "https://api.telegram.org/",
    ] {
        for bot in ["", "bot"] {
            let token = format!("{bot}123456789:{}", "Ab_9-".repeat(7));
            let neighbor = format!("ghp_{}", "x".repeat(36));
            let payload = format!("{left}{token} {neighbor}");
            let result = redact(&payload);
            assert!(
                result.starts_with(&format!("{left}{bot}123456789:***")),
                "{left} {bot}: {result}"
            );
            assert!(!result.contains("Ab_9-"), "{result}");
            assert!(!result.contains(&neighbor), "{result}");
        }
    }
    for prefix in ["a", "Z", "_", "job-a", "a0"] {
        for run_prefix in ["q-", "rv-", "prior-"] {
            let identity = format!(
                "ITEM-000042:job-{prefix}12345678:{run_prefix}{}",
                "a".repeat(32)
            );
            let payload = json!({"research_pending": [{"key": identity}]}).to_string();
            assert_eq!(redact(&payload), payload, "{prefix} {run_prefix}");
        }
    }
    for color in ["\x1b[32m", "\x1b[1;32m", "\x1b[0m"] {
        let token = format!("987654321:{}", "Qa_7-".repeat(7));
        for payload in [
            format!("{color}{token}\x1b[0m"),
            json!([format!("{color}{token}")]).to_string(),
        ] {
            let result = redact(&payload);
            assert!(!result.contains("Qa_7-"), "{result}");
            assert!(result.contains("987654321:***"), "{result}");
        }
    }
    let repr = format!("{{'message': '\\n987654321:{token_body}'}}");
    assert!(redact(&repr).contains("987654321:***"));
}

#[test]
fn azure_connection_string_keys_are_masked_and_source_keeps_identifiers() {
    let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    for text in [
        format!(
            "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey={secret};EndpointSuffix=core.windows.net"
        ),
        format!("Endpoint=sb://ns.servicebus.windows.net/;SharedAccessKey={secret}"),
        format!("conn=AccountName=a,AccountKey={secret}=="),
        format!("https://acct.blob.core.windows.net/?AccountKey={secret}=="),
        format!(
            "log: BlobEndpoint=https://a.blob.core.windows.net/;SharedAccessSignature=sv=2025-01-01&sig={secret}"
        ),
        format!("AccountKey = {secret}"),
        "AccountKey=-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANZq8xR2\n-----END PRIVATE KEY-----"
            .to_owned(),
    ] {
        let out = redact(&text);
        assert!(!out.contains(secret), "{text} -> {out}");
        let out = redact_file_text(&text, false);
        assert!(!out.contains(secret), "{text} -> {out}");
    }
    for (text, kept) in [
        (
            "var creds = new Creds { AccountKey = settings.StorageAccountKey };",
            "AccountKey = settings.StorageAccountKey",
        ),
        (
            "this.accountKey = model.idField;",
            "this.accountKey = model.idField",
        ),
        (
            "dt.PrimaryKey = new DataColumn[] { dt.Columns[0] };",
            "dt.PrimaryKey",
        ),
        (
            "[x](https://a/c?SharedAccessSignature=sv=2020&sig=Zq8xR2vT9pL4mN7k) and",
            ") and",
        ),
        (
            "a,SharedAccessSignature=sv=2020&sig=Zq8xR2vT9pL4mN7k,col2",
            ",col2",
        ),
        (
            "https://a/c?SharedAccessSignature=sv=2020&sig=Zq8xR2vT9pL4mN7k&foo=bar",
            "&foo=bar",
        ),
    ] {
        let out = redact(text);
        assert!(!out.contains("Zq8xR2vT9pL4mN7k"), "{text} -> {out}");
        assert!(out.contains(kept), "{text} -> {out}");
    }
    let spaced = "var creds = new Creds { AccountKey = settings.StorageAccountKey };";
    assert_eq!(redact(spaced), spaced);
    let file_flag = format!("AccountKey={secret};x=1");
    let out = redact_sensitive_text_options(&file_flag, true, false, true, false, false);
    assert!(out.contains("«redacted"), "{out}");
    assert!(!out.contains("wJalrXU"), "{out}");
}

#[test]
fn header_references_and_literal_headers_follow_upstream_cases() {
    let references = [
        "    Authorization: Bearer ${MCP_SKILLS_API_KEY}",
        "headers: { Authorization: `Bearer ${$env.SOME_KEY}` }",
        "curl -H \"Authorization: Bearer $TOKEN\" https://api.example.com",
        "curl -H \"api-key: ${K}\" https://api.example.com",
        "curl -H \"x-api-key: $TOKEN\" https://api.example.com",
        "curl -H \"api-key: $(cat k.txt)\" https://api.example.com",
        "x-api-key: ${K}",
        "curl -H \"x-api-key: ${SERVICE1_API_KEY}\" https://api.example.com",
        "x-api-key: $(cat key.txt)",
        "x-api-key: <token>",
        "x-api-key: {{ secrets.API_KEY }}",
        "x-api-key: {{ secrets['API_KEY'] }}",
        "curl -H \"x-api-key: $(cat $HOME/.config/key)\" https://api.example.com",
        "curl -H \"x-api-key: $(op read op://vault/item/field)\" https://api.example.com",
        "curl -H \"Authorization: Bearer $(gh auth token)\" https://api.example.com",
        "x-api-key: $(vault kv get -field=token secret/svc)",
        "req.Header.Set(\"Authorization: Bearer %s\", tok)",
        r#"rf"((?:Proxy-)?Authorization:\s*)([^\s\"\']+)""#,
    ]
    .join("\n");
    for text in std::iter::once(references.clone()).chain(references.lines().map(str::to_owned)) {
        for redacted in [
            redact_terminal_output(&text, Some("cat deploy/config.txt"), true),
            redact_sensitive_text_options(&text, true, false, true, false, false),
            redact(&text),
        ] {
            assert_eq!(redacted, text);
        }
    }
    let literal = "opaqueLiteral0123456789abcdef";
    for text in [
        format!("Authorization: Bearer {literal}"),
        format!("Authorization: `Bearer {literal}`"),
        format!("Authorization: Bearer ${{X}}{literal}"),
        format!("curl -H \"x-api-key: {literal}\" https://api.example.com"),
        format!("curl -H \"x-api-key: $(echo {literal})\" https://api.example.com"),
        format!("curl -H \"x-api-key: ${{API_KEY:-{literal}}}\" https://api.example.com"),
        format!("curl -H \"x-api-key: $(printf {literal})\" https://api.example.com"),
        format!("INFO upstream x-api-key: ${literal}"),
        format!("INFO upstream x-api-key: &{literal}"),
        format!("INFO upstream x-api-key: prefix|{literal}"),
    ] {
        for redacted in [
            redact(&text),
            redact_sensitive_text_options(&text, true, false, true, false, false),
        ] {
            assert!(!redacted.contains(&literal[..20]), "{text} -> {redacted}");
        }
    }
    let short = "ab-cd-ef-gh-ij-kl";
    for text in [
        format!("curl -H \"x-api-key: $(printf {short})\" https://api.example.com"),
        format!("curl -H 'api-key: $(echo -n {short})' https://api.example.com"),
        format!("x-api-key: $(printf %s {short})"),
        format!("curl -H \"x-api-key: $(cat <<<{short})\" https://api.example.com"),
        format!(
            "curl -H \"x-api-key: $(vault login ${{VAULT_TOKEN:-{short}}})\" https://example.com"
        ),
        format!("curl -H \"x-api-key: $(vault login {short})\" https://example.com"),
        format!("curl -H \"x-api-key: $(gh auth login --with-token {short})\" https://example.com"),
        format!(
            "curl -H \"x-api-key: $(security add-generic-password -s svc -w {short})\" https://example.com"
        ),
        format!(
            "curl -H \"x-api-key: $(vault read auth/token/lookup token={short})\" https://example.com"
        ),
        format!("x-api-key: {{{{ '{short}' }}}}"),
        format!("x-api-key: {{{{ {short} }}}}"),
    ] {
        assert!(
            !redact(&text).contains(short),
            "{text} -> {}",
            redact(&text)
        );
        assert!(
            !redact_terminal_output(&text, Some("cat run.sh"), true).contains(short),
            "{text}"
        );
    }
}

#[test]
fn file_read_code_file_and_secret_file_modes_match_distinctions() {
    let token = "ghp_S1abcdefghijklmnopqrstuvwxyz0Pn2T";
    let out =
        redact_sensitive_text_options(&format!("token: {token}"), true, false, true, false, false);
    assert!(
        !out.contains("S1abcdefghij") && !out.contains("Pn2T"),
        "{out}"
    );
    assert!(out.contains("«redacted:ghp_…»"), "{out}");

    let synth = "3JcQ1UqZ8mNp4Rt6vWx2Yb9Ad0Ef7Gh5Ij2kS";
    for (template, sentinel) in [
        ("ADS_API_TOKEN: {tok}", "«redacted-secret»"),
        ("export FOO_TOKEN='{tok}'", "«redacted-secret»"),
        ("FOO_API_KEY={tok}", "«redacted-secret»"),
        ("{{\"api_key\": \"{tok}\"}}", "«redacted-secret»"),
        ("5|      ADS_API_TOKEN: {tok}", "«redacted-secret»"),
        ("108:ADS_API_TOKEN: {tok}", "«redacted-secret»"),
        ("108-      ADS_API_TOKEN: {tok}", "«redacted-secret»"),
        ("   108\tADS_API_TOKEN: {tok}", "«redacted-secret»"),
        ("   108\texport FOO_TOKEN={tok}", "«redacted-secret»"),
        (
            "GITHUB_TOKEN: ghp_S1abcdefghijklmnopqrstuvwxyz0Pn2T",
            "«redacted:ghp_…»",
        ),
    ] {
        let text = template.replace("{tok}", synth);
        let out = redact_sensitive_text_options(&text, true, true, true, true, false);
        assert!(!out.contains(synth), "{template} -> {out}");
        assert!(!out.contains("ghp_S1"), "{template} -> {out}");
        assert!(out.contains(sentinel), "{template} -> {out}");
    }
    for text in [
        "MAX_TOKENS: 100",
        "{\"apiKey\": \"test\"}",
        "api_key: test",
        "5|ADS_API_TOKEN: 3JcQ1UqZ8mNp4Rt6vWx2Yb9Ad0Ef7Gh5Ij2kS",
    ] {
        assert_eq!(
            redact_sensitive_text_options(text, true, false, true, false, false),
            text,
            "{text}"
        );
    }
    let rc =
        "export SSH_AUTH_SOCK=$HOME/.ssh/agent.sock\nexport DOCKER_AUTH_CONFIG=/home/u/.docker\n";
    let out = redact_sensitive_text_options(
        &format!("{rc}ADS_API_TOKEN: {synth}\n5|MAX_TOKENS: 100\nDB_PASSWORD=~/pw\n"),
        true,
        true,
        true,
        true,
        false,
    );
    assert!(out.starts_with(rc), "{out}");
    assert!(!out.contains(synth), "{out}");
    assert!(out.contains("5|MAX_TOKENS: 100"), "{out}");
    assert!(!out.contains("~/pw"), "{out}");

    // code_file keeps f-string templates and source-shaped assignments, but literal secrets
    // remain masked.
    let template = "f\"postgresql://{user}:{pass}@{host}\"";
    assert_eq!(
        redact_sensitive_text_options(template, true, true, false, false, false),
        template
    );
    let literal = "postgresql://admin:realpassword@db.internal:5432/app";
    assert!(
        !redact_sensitive_text_options(literal, true, true, false, false, false)
            .contains("realpassword")
    );
    let line = "Server=db;PWD={0};Database=x";
    assert_eq!(redact_terminal_output(line, Some("cat app.py"), true), line);
    let line = "Server=db;PWD={P@ssw0rd!};Database=x";
    assert!(!redact_terminal_output(line, Some("cat app.json"), true).contains("P@ssw0rd"));
}

#[test]
fn credential_store_cookies_field_dumps_and_leak_shapes() {
    let weak = "hunter2weak";
    for text in [
        "cookie=opaque-session-value-1234567890; Path=/".to_owned(),
        "export SESSION_COOKIE=opaqueSessionValue1234567890".to_owned(),
        "export SESSION_COOKIE=\"a=1; sid=opaqueSessionValue1234567890\"".to_owned(),
        "INFO upstream Cookie: sid=pre'opaqueSessionValue1234567890".to_owned(),
        "export SESSION_COOKIE='sid='\\''opaqueSessionValue1234567890'".to_owned(),
    ] {
        assert!(
            !redact(&text).contains("opaqueSessionValue1234567890"),
            "{text} -> {}",
            redact(&text)
        );
    }
    for text in [
        "cookies enabled now",
        "cookie_policy: strict",
        "mycookiejar=1",
        "Cookie.set(\"name\", value)",
        "The cookie: it was delicious",
        "the Set-Cookie: header sets state",
        "if cookie == expected:",
        "GET https://example.com/cb?cookie=abc123&x=1",
        "cookie = getCookie()",
        "self.cookie = cookie",
        "cookie=None",
        "cookie=$(cat jar)",
        "{\"cookie\": \"chocolate\"}",
        "{\"apikey\": \"${API_KEY}\"}",
        "{\"x-api-key\": \"${API_KEY}\"}",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }
    let dump =
        "HTTP/2 200\nset-cookie: sid=opaqueSessionValue1234567890; Path=/\ncontent-type: text/html";
    assert!(
        !redact_terminal_output(dump, Some("curl -i https://example.com"), false)
            .contains("opaqueSessionValue1234567890")
    );

    let field = "field password: CONCEALED = \"synthpass.d'X9\"";
    assert_eq!(redact(field), "field password: CONCEALED = \"***\"");
    assert_eq!(
        redact_sensitive_text_options(field, true, false, true, true, false),
        "field password: CONCEALED = \"«redacted-secret»\""
    );
    let dump_line = format!("{field}\nsee https://example.com/docs");
    assert_eq!(
        redact_terminal_output(&dump_line, Some("python dump.py"), true),
        "field password: CONCEALED = \"***\"\nsee https://example.com/docs"
    );
    for text in [
        "Secretary: J.Smith",
        "tokenizer: cl100k_base",
        "token: discussão",
        "author=Smith",
        "The Secretary: J.Smith signed the token: discussão",
        "debug: password is required",
        "Discuss field password: \"not a structured dump\"",
        "field tokenizer: STRING = \"cl100k_base\"",
        "field password:",
        "field token: STRING",
        "field password: CONCEALED = \"\"",
        "field password: CONCEALED = \"${API_KEY}\"",
        "field token: STRING = \"{{ .Values.dbPassword }}\"",
        "field token: STRING = \"true\"",
        "field token: STRING = \"<your token>\"",
        "field password: CONCEALED = \"os.getenv('PASSWORD')\"",
        "field token: \"CPU\"",
        "field token: STRING = \"/home/user/token\"",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }

    // Amazon-ish credential store shapes and spaced values.
    let secret = "opaqueSessionValue1234567890";
    for (text, leak) in [
        (format!("dbpassword: {secret}"), secret),
        (format!("rootpasswd: {secret}"), secret),
        (format!("app.dbpassword={secret}"), secret),
        (
            format!("Host=db;Username=app;Password={secret};Database=x"),
            secret,
        ),
        (
            format!("Server=db;UID=app;PWD={{{secret}}};Database=core"),
            secret,
        ),
        (format!("PGPASSWORD={secret} psql -h db"), secret),
        (format!("MYSQL_PWD={secret}"), secret),
        (format!("SSHPASS={secret} sshpass -e ssh host"), secret),
        (
            "Server=db;User Id=sa;Password=it's-s3cretpw;Database=x".to_owned(),
            "s3cretpw",
        ),
        (
            "host=db user=app password=ab's3cretpw dbname=x".to_owned(),
            "s3cretpw",
        ),
        (
            "conn = 'Server=db;User Id=sa;Password=s3cretpw'".to_owned(),
            "s3cretpw",
        ),
        (
            "c = 'Server=db;User Id=sa;Password=s3cretpw'.format(a)".to_owned(),
            "s3cretpw",
        ),
        (
            "psql 'host=db user=app password=s3cretpw'&& echo ok".to_owned(),
            "s3cretpw",
        ),
        (
            format!("{{\"output\": \"{{\\\"DB_PASSWORD\\\": \\\"{secret}\\\"}}\"}}"),
            secret,
        ),
        (
            format!(
                "{{\"DB_PASSWORD\": \"{}\\\\{}\"}}",
                &secret[..8],
                &secret[8..]
            ),
            &secret[8..],
        ),
        (format!("{{\"my_api_key_value\": \"{secret}\"}}"), secret),
        (format!("{{\"API_TOKEN\": \"{secret}\"}}"), secret),
    ] {
        let out = redact(&text);
        assert!(!out.contains(leak), "{text} -> {out}");
    }
    for text in [
        "passwordless: true",
        "passwordless=true",
        "{\"token_count\": 12}",
        "{\"password_policy\": \"strict-min12\"}",
        "{\"passwordChanged\": \"2015-09-03T16:41:46.000Z\"}",
        "{\"has_password\": \"true\"}",
        "{\"tokenUrl\": \"https://login.example.com/oauth2/token\"}",
        "{\"secret_id\": \"3f2a9c1e-1b2c-4d5e-8f90-123456789abc\"}",
        "{\"secret_name\": \"prod-db-creds\"}",
        "{\"API_TOKEN\": \"<your token>\"}",
        "{\"secretary\": \"Jane Smith\"}",
        "{\"tokenizer\": \"cl100k_base\"}",
    ] {
        assert_eq!(redact(text), text, "{text}");
    }
    for text in [
        format!("backup-sk-{}.txt", "q7Zr4Lm9Xc2Vb5Nw8Kd3Hf6Jt1Pa0Sg7Ye4Uo2"),
        "backup-sk-learn.txt".to_owned(),
        "scikit-learn".to_owned(),
        "x-request-id".to_owned(),
        "deploy-sk-prod-deployment-01".to_owned(),
        "build_hf_transformers_cache".to_owned(),
    ] {
        let out = redact(&text);
        if text.starts_with("backup-sk") {
            assert!(!out.contains("q7Zr4Lm9Xc2"), "{out}");
        } else {
            assert_eq!(out, text, "{text}");
        }
    }
    // NPM reference-only stays; a literal after the reference is masked.
    for reference in ["${NPM_TOKEN}", "\"${NPM_TOKEN}\"", "${NPM_TOKEN?}"] {
        let text = format!("//registry.npmjs.org/:_authToken={reference}\n");
        assert!(
            redact_sensitive_text_options(&text, true, false, true, true, false)
                .contains(reference),
            "{text}"
        );
    }
    let literal_after = format!("//registry.npmjs.org/:_authToken=${{NPM_TOKEN}} {weak}\n");
    let out = redact_sensitive_text_options(&literal_after, true, false, true, true, false);
    assert!(!out.contains(weak), "{out}");
    assert_eq!(
        redact_terminal_output("MAX_TOKENS = 100\n", Some("cat src.py"), false),
        "MAX_TOKENS = 100\n"
    );
}

#[test]
fn secret_file_classification_handles_hermes_homes_and_template_exclusions() {
    assert!(is_secret_file_path("~/.aws/credentials"));
    assert!(is_secret_file_path(r"C:\Users\bob\.aws\credentials"));
    assert!(is_secret_file_path("~/.netrc"));
    assert!(is_secret_file_path("~/.pgpass"));
    assert!(is_secret_file_path("~/.npmrc"));
    assert!(is_secret_file_path("~/.pypirc"));
    assert!(is_secret_file_path("~/.git-credentials"));
    assert!(is_secret_file_path("~/.bashrc"));
    assert!(is_secret_file_path("$HERMES_HOME/config.yaml"));
    assert!(is_secret_file_path("${HERMES_HOME}/config.yaml"));
    assert!(is_secret_file_path("/project/.hermes/config.yaml"));
    assert!(is_secret_file_path(
        "/project/.hermes/backups/config/config.yaml.good.20260914-184559"
    ));
    assert!(!is_secret_file_path("/project/config.yaml"));
    assert!(!is_secret_file_path("docs/credentials"));
    assert!(!is_secret_file_path("~/credentials"));
    assert!(!is_secret_file_path("config.yaml"));
    assert!(!is_secret_file_path("$OTHER/config.yaml"));
    assert!(!is_secret_file_path("/project/.hermes/config.yaml.pdf"));
    assert!(is_env_dump_command(Some("cat /tmp/x && printenv")));
    assert!(!is_env_dump_command(Some("python app.py")));
}

#[test]
fn egress_log_urls_and_derived_scrubs_are_fail_closed() {
    let out = redact_for_egress(
        "curl -H 'Authorization: Bearer opaque0123456789abcdef' https://x.example",
        false,
        false,
    );
    assert!(!out.contains("opaque0123456789abcdef"), "{out}");
    assert!(out.contains("https://x.example"), "{out}");
    let prose = "I'm the bearer of bad news: the deploy failed";
    assert_eq!(redact_for_egress(prose, false, false), prose);
    let jwt = "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
    assert!(!redact_for_egress(jwt, false, false).contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"));
    assert_eq!(
        redact_for_egress("x Bearer [redacted-jwt] y", false, false),
        "x Bearer [redacted] y"
    );
    let urls = redact_for_egress(
        "https://x.example/y?access_token=Zo4q8vN3kPw2xR7tL&page=2",
        true,
        false,
    );
    assert!(!urls.contains("Zo4q8vN3kPw2xR7tL"), "{urls}");
    assert!(urls.contains("page=2"), "{urls}");
    let page_token = redact_for_egress(
        "https://x.example/y?pageToken=Zo4q8vN3kPw2xR7tL&page=2",
        true,
        false,
    );
    assert!(!page_token.contains("Zo4q8vN3kPw2xR7tL"), "{page_token}");
    let page = "https://x.example/y?page=Zo4q8vN3kPw2xR7tL&token_count=17";
    assert_eq!(redact_for_egress(page, true, false), page);
    let log = redact_log_urls("GET https://x.example/cb?token=SECRET123&view=public");
    assert!(!log.contains("SECRET123"), "{log}");
    assert!(log.contains("view=public"), "{log}");
    assert_eq!(
        redact_log_urls("relative?token=SECRET123"),
        "relative?token=SECRET123"
    );
    let derived =
        redact_derived_text("call +4915123456789 and /resume?token=REL_SECRET&view=public");
    assert!(!derived.contains("4915123456789"), "{derived}");
    assert!(!derived.contains("REL_SECRET"), "{derived}");
    assert!(derived.contains("view=public"), "{derived}");
    assert_eq!(REDACTION_UNAVAILABLE, "[redaction-unavailable]");
}

async fn read_json(workspace: &Arc<Workspace>, path: &str) -> Value {
    let raw = read_file_tool::invoke(Arc::clone(workspace), &json!({"path": path}))
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[tokio::test]
async fn read_file_refuses_project_env_and_hermes_credential_stores() {
    let temporary = tempfile::tempdir().unwrap();
    let profile = temporary.path().join("profile");
    std::fs::create_dir_all(profile.join("vault")).unwrap();
    std::fs::write(profile.join(".env"), "API_KEY=sk-secret-value-1234567890\n").unwrap();
    std::fs::write(profile.join("auth.json"), "{\"token\":\"secret\"}\n").unwrap();
    std::fs::write(profile.join("vault/vault.key"), "secret-key").unwrap();
    std::fs::write(profile.join("notes.txt"), "safe\n").unwrap();
    let workspace = Arc::new(Workspace::open(&profile, &temporary.path().join("state")).unwrap());

    let env = read_json(&workspace, ".env").await;
    assert!(
        env["error"]
            .as_str()
            .unwrap()
            .contains("secret-bearing environment file"),
        "{env}"
    );
    let safe = read_json(&workspace, "notes.txt").await;
    assert_eq!(safe["content"], "1|safe");

    hermes_config::credentials::activate(&profile);
    let auth = read_json(&workspace, "auth.json").await;
    assert!(
        auth["error"].as_str().unwrap().contains("credential store"),
        "{auth}"
    );
    let vault = read_json(&workspace, "vault/vault.key").await;
    assert!(
        vault["error"]
            .as_str()
            .unwrap()
            .contains("credential vault"),
        "{vault}"
    );
}

#[test]
fn terminal_output_uses_command_aware_secret_file_modes() {
    let output = "MISTRAL_API_KEY=abc123opaqueSecretValue\nDEBUG=true\n";
    let red = redact_terminal_output(output, Some("cat .env"), false);
    assert!(!red.contains("abc123opaqueSecretValue"), "{red}");
    assert!(red.contains("DEBUG=true"), "{red}");
    let dash = redact_terminal_output(
        "   108\tADS_API_TOKEN: 3JcQ1UqZ8mNp4Rt6vWx2Yb9Ad0Ef7Gh5Ij2kS\n",
        Some("cat -n .env"),
        false,
    );
    assert!(
        !dash.contains("3JcQ1UqZ8mNp4Rt6vWx2Yb9Ad0Ef7Gh5Ij2kS"),
        "{dash}"
    );
    let example = redact_terminal_output(
        "MISTRAL_API_KEY=placeholder_value_here",
        Some("cat .env.example"),
        false,
    );
    assert_eq!(example, "MISTRAL_API_KEY=placeholder_value_here");
    let source = "CONFIG = {'BRAVE_API_KEY': 'fixture-value-1234567890'}";
    assert_eq!(
        redact_terminal_output(source, Some("python dump_source.py"), true),
        source
    );
    let diagnostic = "E       kwargs={'env': {'BRAVE_API_KEY': 'opaque-brave-value-1234567890'}}";
    let red = redact_terminal_output(diagnostic, Some("uv run pytest"), true);
    assert!(!red.contains("opaque-brave-value"), "{red}");
    assert!(red.contains("'BRAVE_API_KEY': '***'"), "{red}");
}

#[test]
fn sendgrid_keys_mask_both_segments_and_keep_code_aliases() {
    let key_id = "q7Zr4Lm9Xc2Vb5Nw8Kd3Hf";
    let secret = "Ab3dE5gH7jK9mN1pQ3sT5vX7zB9dF1hJ3kL5nP7rT9v";
    for template in ["key: {}", "curl -H 'Authorization: x {}' api", "{}"] {
        let text = template.replace("{}", &format!("SG.{key_id}.{secret}"));
        for out in [
            redact(&text),
            redact_sensitive_text_options(&text, true, false, true, true, false),
        ] {
            assert!(!out.contains(key_id), "{out}");
            assert!(!out.contains(secret), "{out}");
        }
    }
    for out in [
        redact(&format!("key: SG.{key_id}")),
        redact_sensitive_text_options(&format!("key: SG.{key_id}"), true, false, true, true, false),
    ] {
        assert!(!out.contains(key_id), "{out}");
    }
    assert_eq!(redact("SG.short"), "SG.short");
    for line in [
        "        rebound = SG.rebound_binding_fields(",
        "value = SG.rebound_binding_fields",
        "x = SG.selector_unchanged(a)",
        "value = SG.REBOUND_BINDING_FIELDS",
        "SG.reboundBindingFieldsXX(a)",
    ] {
        assert_eq!(redact(line), line, "{line}");
    }
    for key_id in ["rebound_binding_fields", "q7Zr4Lm9Xc2Vb5Nw8Kd3Hf"] {
        for secret in [
            "Ab3dE5gH7jK9mN1pQ3sT5vX7zB9dF1hJ3kL5nP7rT9v",
            "Ab3dE5gH7jK9mN1pQ3sT5vX7zB9dF1hJ3kL5nP7",
        ] {
            let text = format!("key: SG.{key_id}.{secret}");
            assert!(
                !redact(&text).contains(&secret[secret.len() - 12..]),
                "{}",
                redact(&text)
            );
            let file = redact_sensitive_text_options(&text, true, false, true, true, false);
            assert!(!file.contains(&secret[secret.len() - 12..]), "{file}");
        }
    }
}

#[test]
fn cli_flag_contexts_match_upstream_source_and_prose_guards() {
    for text in [
        "X}-token context.\", +",
        "print(\"a)-token bcd\")",
        "{\"msg\": \"done)-token abc\"}",
        r"const re = /^x within the (\\d+)-token context/u;",
        "template `${n}-token budget`",
        "arg(\"--token\", \"Service-account token to store in .env\")",
        "(\"python\", [\"--token\", \"-c\", \"print(1)\"])",
        "@click.option(\"--token\", \"token\")",
        "SENSITIVE_FLAGS = [\"--password\", \"passwd\", \"--token\", \"secret\"]",
        "_FLAG_FOR = {\"api\": \"--api-key\", \"base_url\": \"--base-url\", \"reasoning\": \"--reasoning\"}",
    ] {
        assert_eq!(redact(text), text, "{text}");
        assert_eq!(
            redact_sensitive_text_options(text, true, false, true, false, false),
            text
        );
        assert_eq!(redact_terminal_output(text, Some("cat src.ts"), true), text);
        assert_eq!(redact_for_egress(text, false, false), text);
    }
    for (text, secret) in [
        ("--token abc123", "abc123"),
        ("docker run --token abc123", "abc123"),
        ("tool --password \"S3cretPassw0rd!x\"", "S3cretPassw0rd!x"),
        ("\" -token abc123\"", "abc123"),
        ("EXTRA_ARGS=--password=hunter2Secret9", "hunter2Secret9"),
        ("args=(--password hunter2Secret9)", "hunter2Secret9"),
        ("2|--password hunter2Secret9", "hunter2Secret9"),
        ("run.sh:3:--password hunter2Secret9", "hunter2Secret9"),
        ("tool \\--password hunter2Secret9", "hunter2Secret9"),
        ("tool\n--api-key abc123def456", "abc123def456"),
        (
            "gcloud x --args=a,--password hunter2Secret9",
            "hunter2Secret9",
        ),
        ("run(a)--token=hunter2Secret9", "hunter2Secret9"),
        ("args=a,-token hunter2Secret9", "hunter2Secret9"),
        ("x;-password=hunter2Secret9", "hunter2Secret9"),
        ("./bin/-token hunter2Secret9", "hunter2Secret9"),
        (
            "subprocess.run(['cmd','-token','hunter2Secret9'])",
            "hunter2Secret9",
        ),
        ("[\"--password\", \"hunter2Secret9\"]", "hunter2Secret9"),
        (
            "[\"docker\", \"login\", \"-u\", \"me\", \"-p\", \"hunter2Secret9\"]",
            "hunter2Secret9",
        ),
    ] {
        for out in [
            redact(text),
            redact_sensitive_text_options(text, true, false, true, false, false),
            redact_terminal_output(text, Some("ps aux"), true),
            redact_for_egress(text, false, false),
        ] {
            assert!(!out.contains(secret), "{text} -> {out}");
            assert!(
                out.contains("-token")
                    || out.contains("-password")
                    || out.contains("--api-key")
                    || out.contains("\"-p\""),
                "{text} -> {out}"
            );
        }
    }
}

#[test]
fn unterminated_multiline_and_continuation_flag_and_header_shapes() {
    let secret = "Zq8xR2vT9pL4mN7k";
    for text in [
        format!("tool --password \"Abc\n{secret}\""),
        format!("tool --password \"a\\\"b {secret}\""),
        format!("tool --password 'Abc'\\''def {secret}'"),
        format!("docker login -u me -p 'Abc'\\''def {secret}' ghcr.io"),
        format!("tool --password \"{secret} tail words\nnext line stays"),
        format!("tool --password '{secret} tail words\nnext line stays"),
        format!("tool --password \"Abc\\\n{secret}\""),
    ] {
        for out in [
            redact(&text),
            redact_sensitive_text_options(&text, true, false, true, false, false),
            redact_terminal_output(&text, Some("ps aux"), true),
            redact_for_egress(&text, false, false),
        ] {
            assert!(!out.contains(secret), "{text:?} -> {out}");
        }
        if text.contains("next line stays") {
            assert!(redact(&text).contains("next line stays"), "{text:?}");
        }
    }
    // Unterminated quotes consume the rest of the line, not only the first word.
    let unterminated = format!("tool --password \"{secret} trailing-words");
    let masked = redact(&unterminated);
    assert!(
        !masked.contains(secret) && !masked.contains("trailing-words"),
        "{masked}"
    );

    // Curl continuation shapes (option and value split across shell lines, escaped newlines,
    // unquoted values, single quotes inside double quotes).
    for text in [
        format!("curl -H \\\n  \"x-api-key: {secret}\" \\\n  https://example.com"),
        format!("curl --header \\\n  'Authorization: Bearer {secret}' https://example.com"),
        format!("curl -H \"x-api-key: Abc'def {secret}\" https://example.com"),
        format!("curl -H \"Authorization: Bearer {secret}\\\ncontinued\" https://example.com"),
        format!("curl -H \\\n x-api-key:{secret} https://example.com"),
        format!("curl -H x-api-key:{secret} https://example.com"),
        format!("curl --header=Cookie:sid={secret}; Path=/ https://example.com"),
    ] {
        let out = redact(&text);
        assert!(!out.contains(secret), "{text:?} -> {out}");
        assert!(out.contains("https://example.com"), "{text:?} -> {out}");
    }
    // A normal continued header line carried by curl is handled by the curl pass, not swallowed
    // as a raw header line with syntax corruption.
    let continued = format!("curl -H \\\n  \"x-api-key: {secret}\" \\\n  https://example.com");
    let out = redact(&continued);
    assert!(out.contains("curl -H"), "{out}");
    assert!(out.contains("\"x-api-key: ***\""), "{out}");
}

#[test]
fn debug_support_redaction_scrubs_emails_headers_urls_and_argv() {
    let text = format!(
        "user alice@example.com\n\
         headers={{'Proxy-Authorization': 'Basic {}'}}\n\
         Command ['provider', '--api-key', '{}']\n\
         Bearer {}\n\
         https://a.invalid/?next=%2Fx%3Ffoo%26token%3D{}\n\
         --header X-API-Key {}\n\
         systemd user@1000.service stays\n",
        "headerCanary0123456789",
        "argvCanary0123456789",
        "bearerCanary0123456789",
        "urlCanary0123456789",
        "headerCanary0123456789",
    );
    let out = redact_debug_support_text(&text, None);
    for secret in [
        "alice@example.com",
        "headerCanary0123456789",
        "argvCanary0123456789",
        "bearerCanary0123456789",
        "urlCanary0123456789",
    ] {
        assert!(!out.contains(secret), "{out}");
    }
    assert!(out.contains("[REDACTED_EMAIL]"), "{out}");
    assert!(out.contains("user@1000.service"), "{out}");
    assert_eq!(
        redact_debug_support_text(&"x".repeat(50), Some(10)),
        "x".repeat(10)
    );
    // Idempotent and fixed-point on already-masked prose/auth challenges.
    assert_eq!(
        redact_debug_support_text("--header X-API-Key Basic [REDACTED]", None),
        "--header X-API-Key Basic [REDACTED]"
    );
    assert_eq!(
        redact_debug_support_text("Bearer realm=\"api\"", None),
        "Bearer realm=\"api\""
    );
}
