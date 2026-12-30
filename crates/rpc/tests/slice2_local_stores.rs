#![forbid(unsafe_code)]

//! End-to-end coverage for slice-2 local-store RPCs: projects, i18n catalogs, onboarding,
//! plugins/catalog lookup and cron management/admissions.

use std::path::PathBuf;
use std::time::Duration;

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

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        frame
            .get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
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
}

fn profile_dir(dir: &tempfile::TempDir) -> PathBuf {
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[tokio::test]
async fn projects_crud_folders_active_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let workspace = dir.path().join("repo-one");
    let second = dir.path().join("repo-two");
    let nested = workspace.join("src").join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;

    assert_eq!(
        wire.result("projects.list", json!({})).await,
        json!({"projects": [], "active_id": null})
    );
    let created = wire
        .result(
            "projects.create",
            json!({"name": "My Repo", "folders": [workspace.to_string_lossy()], "use": true}),
        )
        .await;
    let project = created["project"].clone();
    let id = project["id"].as_str().unwrap().to_owned();
    assert_eq!(project["slug"], "my-repo");
    assert_eq!(project["archived"], false);
    assert_eq!(project["folders"][0]["is_primary"], true);
    let listing = wire.result("projects.list", json!({})).await;
    assert_eq!(listing["active_id"], id);
    assert_eq!(listing["projects"].as_array().unwrap().len(), 1);

    let duplicate = wire
        .error(
            "projects.create",
            json!({"name": "Duplicate", "folders": [workspace.to_string_lossy()]}),
        )
        .await;
    assert_eq!(duplicate["code"], 5063);
    assert!(
        duplicate["message"]
            .as_str()
            .unwrap()
            .contains("folder already belongs to project")
    );
    assert_eq!(
        wire.error("projects.get", json!({"id": "nope"})).await["code"],
        5062
    );
    assert_eq!(
        wire.error("projects.list", json!({"extra": true})).await["code"],
        4000
    );

    let updated = wire
        .result(
            "projects.update",
            json!({"id": id, "name": "Renamed", "color": "red"}),
        )
        .await;
    assert_eq!(updated["project"]["name"], "Renamed");
    assert_eq!(updated["project"]["color"], "red");
    let cleared = wire
        .result("projects.update", json!({"id": id, "color": ""}))
        .await;
    assert_eq!(cleared["project"]["color"], Value::Null);

    let added = wire
        .result(
            "projects.add_folder",
            json!({"id": id, "path": second, "label": "Second", "is_primary": true}),
        )
        .await;
    let folders = added["project"]["folders"].as_array().unwrap();
    assert_eq!(folders.len(), 2);
    assert_eq!(
        added["project"]["primary_path"],
        second.to_string_lossy().to_string()
    );
    let primary = folders
        .iter()
        .find(|folder| folder["path"] == second.to_string_lossy().to_string())
        .unwrap();
    assert_eq!(primary["label"], "Second");
    assert_eq!(primary["is_primary"], true);

    let repointed = wire
        .result(
            "projects.remove_folder",
            json!({"id": id, "path": second.to_string_lossy()}),
        )
        .await;
    assert_eq!(
        repointed["project"]["primary_path"],
        workspace.to_string_lossy().to_string()
    );
    assert_eq!(repointed["project"]["folders"].as_array().unwrap().len(), 1);

    let resolved = wire
        .result("projects.for_cwd", json!({"cwd": nested.to_string_lossy()}))
        .await;
    assert_eq!(resolved["project"]["id"], id);
    assert!(resolved["branch"].is_string());
    let unresolved = wire
        .result(
            "projects.for_cwd",
            json!({"cwd": dir.path().to_string_lossy()}),
        )
        .await;
    assert_eq!(unresolved["project"], Value::Null);

    let cleared = wire
        .result("projects.set_active", json!({"id": null}))
        .await;
    assert_eq!(cleared["active_id"], Value::Null);
    let active = wire.result("projects.set_active", json!({"id": id})).await;
    assert_eq!(active["active_id"], id);
    assert_eq!(
        wire.error("projects.set_active", json!({"id": "missing"}))
            .await["code"],
        5062
    );

    let archived = wire.result("projects.archive", json!({"id": id})).await;
    assert_eq!(archived["projects"][0]["archived"], true);
    let restored = wire
        .result("projects.archive", json!({"id": id, "restore": true}))
        .await;
    assert_eq!(restored["projects"][0]["archived"], false);

    let deleted = wire.result("projects.delete", json!({"id": id})).await;
    assert_eq!(deleted["projects"], json!([]));
    assert_eq!(
        wire.error("projects.delete", json!({"id": id})).await["code"],
        5062
    );
}

#[tokio::test]
async fn projects_discover_repos_and_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let repo = dir.path().join("tree-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/trunk\n").unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;

    let created = wire
        .result(
            "session.create",
            json!({
                "source": "tui",
                "cwd": repo.to_string_lossy(),
                "messages": [{"role": "user", "content": "hello tree"}],
            }),
        )
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let project = wire
        .result(
            "projects.create",
            json!({"name": "Tree Repo", "folders": [repo.to_string_lossy()]}),
        )
        .await;
    let project_id = project["project"]["id"].as_str().unwrap().to_owned();

    let tree = wire.result("projects.tree", json!({})).await;
    let explicit = tree["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|project| project["id"] == project_id)
        .expect("explicit project present");
    assert_eq!(explicit["label"], "Tree Repo");
    assert_eq!(explicit["sessionCount"], 1);
    assert_eq!(explicit["previewSessions"][0]["id"], sid);
    assert_eq!(explicit["previewSessions"][0]["profile"], "default");
    assert_eq!(explicit["repos"][0]["groups"][0]["label"], "trunk");
    assert_eq!(explicit["sessionIds"], json!([sid]));
    assert_eq!(tree["scoped_session_ids"], json!([sid]));
    assert_eq!(tree["projects"].as_array().unwrap().len(), 1);

    let hydrated = wire
        .result(
            "projects.project_sessions",
            json!({"project_id": project_id}),
        )
        .await;
    assert_eq!(hydrated["project"]["id"], project_id);
    let lane = &hydrated["project"]["repos"][0]["groups"][0];
    assert_eq!(lane["sessions"][0]["id"], sid);
    assert_eq!(lane["sessions"][0]["profile"], "default");
    assert_eq!(
        wire.error("projects.project_sessions", json!({"project_id": ""}))
            .await["code"],
        5063
    );

    let recorded = wire
        .result(
            "projects.record_repos",
            json!({"repos": [{"root": repo.to_string_lossy(), "label": "tree-repo"}]}),
        )
        .await;
    assert_eq!(recorded["accepted"], true);
    let discover = wire.result("projects.discover_repos", json!({})).await;
    let by_root = discover["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["root"] == repo.canonicalize().unwrap().to_string_lossy().to_string())
        .expect("recorded repo present");
    assert_eq!(by_root["label"], "tree-repo");
    assert_eq!(by_root["sessions"], 1);
    assert_eq!(discover["discovery_policy"]["enabled"], true);

    let stale = wire
        .result(
            "projects.record_repos",
            json!({
                "repos": [],
                "discovery_policy": {"enabled": false, "roots": [], "exclude_paths": []},
            }),
        )
        .await;
    assert_eq!(stale["accepted"], false);
    let again = wire.result("projects.discover_repos", json!({})).await;
    assert_eq!(again["repos"].as_array().unwrap().len(), 1);

    let custom = dir.path().join("custom-repo");
    std::fs::create_dir_all(custom.join(".git")).unwrap();
    let scanned = wire
        .result("projects.discover_repos", json!({"scan": true}))
        .await;
    assert!(scanned["repos"].is_array());
}

#[tokio::test]
async fn i18n_overlay_and_plugin_pack() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::create_dir_all(root.join("locales")).unwrap();
    std::fs::write(
        root.join("locales").join("de.yaml"),
        "approval:\n  denied: Overlay-DE\n",
    )
    .unwrap();
    let plugin = root.join("plugins").join("hermes-lang-ko");
    std::fs::create_dir_all(plugin.join("locales")).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: hermes-lang-ko\nversion: 1.0.0\ndescription: Korean pack\nprovides_locales:\n  - id: ko\n    endonym: 한국어\n",
    )
    .unwrap();
    std::fs::write(plugin.join("locales").join("ko.yaml"), "{}\n").unwrap();
    std::fs::write(
        plugin.join("locales").join("ko.desktop.yaml"),
        "settings:\n  title: 모델 가격\n",
    )
    .unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "plugins:\n  enabled:\n    - hermes-lang-ko\n",
    )
    .unwrap();
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;

    let languages = wire.result("i18n.languages", json!({})).await;
    let rows = languages["languages"].as_array().unwrap();
    assert_eq!(rows[0]["id"], "en");
    let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    let mut sorted = ids[1..].to_vec();
    sorted.sort_unstable();
    assert_eq!(&ids[1..], sorted.as_slice());
    let arabic = rows.iter().find(|row| row["id"] == "ar").unwrap();
    assert_eq!(arabic["rtl"], true);
    assert_eq!(arabic["source"], "bundled");
    assert_eq!(arabic["surfaces"], json!(["core", "tui"]));
    let korean = rows.iter().find(|row| row["id"] == "ko").unwrap();
    assert_eq!(korean["endonym"], "한국어");
    assert_eq!(korean["source"], "plugin:hermes-lang-ko");
    assert!(
        korean["surfaces"]
            .as_array()
            .unwrap()
            .contains(&json!("desktop"))
    );
    let german = rows.iter().find(|row| row["id"] == "de").unwrap();
    assert_eq!(german["source"], "bundled");
    assert!(
        german["surfaces"]
            .as_array()
            .unwrap()
            .contains(&json!("core"))
    );

    assert_eq!(
        wire.result("i18n.catalog", json!({"lang": "de"})).await,
        json!({"lang": "de", "surface": "core", "messages": {"approval.denied": "Overlay-DE"}})
    );
    assert_eq!(
        wire.result("i18n.catalog", json!({"lang": "ko", "surface": "desktop"}))
            .await,
        json!({"lang": "ko", "surface": "desktop", "messages": {"settings.title": "모델 가격"}})
    );
    assert_eq!(
        wire.result("i18n.catalog", json!({"lang": "xx-nope"}))
            .await,
        json!({"lang": "en", "surface": "core", "messages": {}})
    );
    assert_eq!(
        wire.error("i18n.catalog", json!({"lang": "ko", "surface": "web"}))
            .await["code"],
        4002
    );
}

#[tokio::test]
async fn onboarding_state_set_run_start_skip() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(root.join("config.yaml"), "onboarding:\n  run: false\n").unwrap();
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;

    let state = wire.result("onboarding.state", json!({})).await;
    assert_eq!(
        state,
        json!({"run": false, "eligible": false, "session_id": null, "run_id": null})
    );
    assert_eq!(
        wire.error("onboarding.set_run", json!({})).await["code"],
        4002
    );
    assert_eq!(
        wire.error("onboarding.set_run", json!({"run": "yes"}))
            .await["code"],
        4002
    );
    let written = wire
        .result(
            "onboarding.set_run",
            json!({"run": true, "mark_profile_offered": true}),
        )
        .await;
    assert_eq!(written["run"], true);
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");
    assert!(config.contains("profile_build_offered: true"), "{config}");
    let sessionless = wire
        .result("onboarding.state", json!({"sessionless": true}))
        .await;
    assert_eq!(sessionless["step"], "preferences");
    assert_eq!(sessionless["started"], false);

    std::fs::write(root.join(".env"), "OPENROUTER_API_KEY=sk-test\n").unwrap();
    let eligible = wire.result("onboarding.state", json!({})).await;
    assert_eq!(eligible["eligible"], true);

    let started = wire
        .result("onboarding.start", json!({"locale": "en"}))
        .await;
    let stored = started["stored_session_id"].as_str().unwrap().to_owned();
    assert_eq!(started["session_id"], stored);
    assert_eq!(started["resumed"], false);
    assert!(!started["run_id"].as_str().unwrap().is_empty());
    let active = wire.result("onboarding.state", json!({})).await;
    assert_eq!(active["session_id"], stored);
    assert_eq!(active["run_id"], started["run_id"]);
    let again = wire.result("onboarding.start", json!({})).await;
    assert_eq!(again["stored_session_id"], stored);
    assert_eq!(again["resumed"], true);
    let skipped = wire
        .result("onboarding.skip", json!({"session_id": stored}))
        .await;
    assert_eq!(skipped["skipped"], true);
    let after = wire.result("onboarding.state", json!({})).await;
    assert_eq!(after["session_id"], Value::Null);
    assert_eq!(after["run_id"], Value::Null);
    let rerun = wire
        .result("onboarding.start", json!({"rerun": true}))
        .await;
    assert_ne!(rerun["stored_session_id"], stored);
    assert_eq!(rerun["resumed"], false);
    assert_eq!(
        wire.error("onboarding.skip", json!({"session_id": "missing"}))
            .await["code"],
        4001
    );
}

#[tokio::test]
async fn plugins_list_manage_toggle_settings_remove_catalog_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let plugin = root.join("plugins").join("demo-plugin");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: demo-plugin\nversion: 1.0.0\ndescription: Demo plugin\nprovides_tools:\n  - demo_tool\nconfig_schema:\n  greeting:\n    type: str\n    default: hi\n  secret_token:\n    type: secret\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("plugin-catalog")).unwrap();
    let sha = "a".repeat(40);
    std::fs::write(
        root.join("plugin-catalog").join("weather.yaml"),
        format!(
            "name: weather\nrepo: https://github.com/fx/weather\nsha: {sha}\ndescription: d\nmaintainer: fx\ntier: official\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("plugin-catalog").join("removed.yaml"),
        "removed:\n  - name: pulled\n    repo: https://github.com/fx/pulled\n    reason: gone\n",
    )
    .unwrap();
    std::fs::write(
        root.join("plugin-catalog").join("pulled.yaml"),
        format!(
            "name: pulled\nrepo: https://github.com/fx/pulled\nsha: {sha}\ndescription: d\nmaintainer: fx\n"
        ),
    )
    .unwrap();
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;

    let legacy = wire.result("plugins.list", json!({})).await;
    assert_eq!(legacy["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(legacy["plugins"][0]["name"], "demo-plugin");
    assert_eq!(legacy["plugins"][0]["enabled"], false);
    assert_eq!(legacy["plugins"][0]["tools"], 1);

    let managed = wire
        .result("plugins.manage", json!({"action": "list"}))
        .await;
    assert_eq!(managed["user_count"], 1);
    assert_eq!(managed["bundled_count"], 0);
    let row = &managed["plugins"][0];
    assert_eq!(row["key"], "demo-plugin");
    assert_eq!(row["status"], "disabled");
    assert_eq!(row["settings_schema"][0]["key"], "greeting");
    assert_eq!(row["settings_schema"][1]["type"], "secret");

    let toggled = wire
        .result(
            "plugins.manage",
            json!({"action": "toggle", "key": "demo-plugin", "enable": true}),
        )
        .await;
    assert_eq!(toggled["ok"], true);
    assert_eq!(toggled["unchanged"], false);
    assert_eq!(toggled["name"], "demo-plugin");
    assert_eq!(toggled["plugin"]["status"], "enabled");
    let enabled = wire.result("plugins.list", json!({})).await;
    assert_eq!(enabled["plugins"][0]["enabled"], true);
    let unchanged = wire
        .result(
            "plugins.manage",
            json!({"action": "toggle", "key": "demo-plugin", "enable": true}),
        )
        .await;
    assert_eq!(unchanged["unchanged"], true);
    assert_eq!(
        wire.error("plugins.manage", json!({"action": "toggle"}))
            .await["code"],
        4019
    );

    let secret = wire
        .error(
            "plugins.manage",
            json!({"action": "settings", "key": "demo-plugin", "values": {"secret_token": "x"}}),
        )
        .await;
    assert_eq!(secret["code"], 4021);
    assert!(
        secret["message"]
            .as_str()
            .unwrap()
            .contains("stored in .env")
    );
    let saved = wire
        .result(
            "plugins.manage",
            json!({"action": "settings", "key": "demo-plugin", "values": {"greeting": "hello"}}),
        )
        .await;
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["written"], json!(["greeting"]));
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("greeting: hello"), "{config}");

    assert_eq!(
        wire.error("plugins.manage", json!({"action": "install"}))
            .await["code"],
        4019
    );
    assert_eq!(
        wire.error(
            "plugins.manage",
            json!({"action": "install", "identifier": "owner/repo"}),
        )
        .await["code"],
        5026
    );
    let inspected = wire
        .result(
            "plugins.manage",
            json!({"action": "inspect", "identifier": "owner/repo"}),
        )
        .await;
    assert_eq!(inspected["ok"], false);

    assert_eq!(
        wire.result("plugins.catalog.lookup", json!({"name": "weather"}))
            .await,
        json!({
            "status": "found",
            "entry": {
                "name": "weather",
                "repo": "https://github.com/fx/weather",
                "sha": sha,
                "subdir": "",
                "tier": "official",
            },
        })
    );
    assert_eq!(
        wire.result("plugins.catalog.lookup", json!({"name": "Weather"}))
            .await,
        json!({"status": "invalid_name"})
    );
    assert_eq!(
        wire.result("plugins.catalog.lookup", json!({"name": "pulled"}))
            .await,
        json!({"status": "unknown"})
    );
    assert_eq!(
        wire.result("plugins.catalog.lookup", json!({"name": "missing"}))
            .await,
        json!({"status": "unknown"})
    );

    let removed = wire
        .result(
            "plugins.manage",
            json!({"action": "remove", "name": "demo-plugin"}),
        )
        .await;
    assert_eq!(removed, json!({"ok": true, "name": "demo-plugin"}));
    assert!(!plugin.exists());
    assert_eq!(
        wire.error(
            "plugins.manage",
            json!({"action": "remove", "name": "../escape"})
        )
        .await["code"],
        5026
    );
}

#[tokio::test]
async fn cron_manage_and_admission_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;

    let empty = wire.result("cron.manage", json!({"action": "list"})).await;
    assert_eq!(empty["success"], true);
    assert_eq!(empty["count"], 0);
    assert_eq!(empty["jobs"], json!([]));

    let created = wire
        .result(
            "cron.manage",
            json!({
                "action": "add",
                "name": "hourly-report",
                "schedule": "every 1h",
                "prompt": "say hi",
                "deliver": "local",
            }),
        )
        .await;
    assert_eq!(created["success"], true, "{created}");
    let job_id = created["job_id"].as_str().unwrap().to_owned();
    let listed = wire
        .result(
            "cron.manage",
            json!({"action": "list", "include_disabled": true}),
        )
        .await;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["jobs"][0]["name"], "hourly-report");
    let paused = wire
        .result(
            "cron.manage",
            json!({"action": "pause", "name": "hourly-report"}),
        )
        .await;
    assert_eq!(paused["success"], true);
    let hidden = wire.result("cron.manage", json!({"action": "list"})).await;
    assert_eq!(hidden["count"], 0);
    let resumed = wire
        .result(
            "cron.manage",
            json!({"action": "resume", "name": "hourly-report"}),
        )
        .await;
    assert_eq!(resumed["success"], true);
    assert_eq!(
        wire.error("cron.manage", json!({"action": "explode"}))
            .await["code"],
        4016
    );

    let submitted = wire
        .result(
            "cron.submit",
            json!({"job_id": job_id, "request_id": "fire-1", "extra_prompt": null}),
        )
        .await;
    let session_id = submitted["session_id"].as_str().unwrap().to_owned();
    let admission_id = submitted["admission_id"].as_str().unwrap().to_owned();
    assert!(session_id.starts_with("cron_"));
    let retried = wire
        .result(
            "cron.submit",
            json!({"job_id": job_id, "request_id": "fire-1", "extra_prompt": null}),
        )
        .await;
    assert_eq!(retried["admission_id"], admission_id);
    let status = wire
        .result(
            "cron.status",
            json!({"session_id": session_id, "admission_id": admission_id}),
        )
        .await;
    assert_eq!(status["status"], "queued");
    assert_eq!(status["result"], Value::Null);
    let cancelled = wire
        .result(
            "cron.cancel",
            json!({"session_id": session_id, "admission_id": admission_id}),
        )
        .await;
    assert_eq!(cancelled["ok"], true);
    let terminal = wire
        .result(
            "cron.status",
            json!({"session_id": session_id, "admission_id": admission_id}),
        )
        .await;
    assert_eq!(terminal["status"], "terminal");
    assert_eq!(terminal["result"][3], "cancelled");
    let recovered = wire
        .result(
            "cron.recover",
            json!({"job_id": job_id, "request_id": "fire-1", "extra_prompt": null}),
        )
        .await;
    assert_eq!(recovered["status"], "terminal");
    assert_eq!(recovered["session_id"], session_id);
    assert_eq!(recovered["job"]["id"], job_id);
    let missing = wire
        .result(
            "cron.recover",
            json!({"job_id": job_id, "request_id": "nope", "extra_prompt": null}),
        )
        .await;
    assert_eq!(missing, json!({"status": "missing", "result": null}));
    let conflict = wire
        .error(
            "cron.recover",
            json!({"job_id": job_id, "request_id": "fire-1", "extra_prompt": "different"}),
        )
        .await;
    assert_eq!(conflict["data"]["reason"], "admission_conflict");
    let not_found = wire
        .error(
            "cron.submit",
            json!({"job_id": "missing-job", "request_id": "fire-2", "extra_prompt": null}),
        )
        .await;
    assert_eq!(not_found["data"]["reason"], "not_found");
    let removed = wire
        .result(
            "cron.manage",
            json!({"action": "remove", "name": "hourly-report"}),
        )
        .await;
    assert_eq!(removed["success"], true);
}
