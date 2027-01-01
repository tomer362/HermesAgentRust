//! `hermes verify` — detect a project's run recipe and smoke-test it.
//!
//! Ports upstream `hermes_cli/verify_cmd.py` and the static recipe/runner boundary in
//! `agent/verify/{environment,recipes,runner}.py`: recipe detection order, `.hermes/environment.json`
//! manifest loading/saving, bootstrap -> build -> test -> start readiness -> teardown, JSON and
//! human reports. Project-facts merging and the verification-evidence ledger remain gaps.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

const MANIFEST_VERSION: u32 = 1;
const TAIL_CHARS: usize = 2000;
const PHASE_ORDER: [&str; 3] = ["bootstrap", "build", "test"];

pub struct VerifyArgs {
    pub path: Option<PathBuf>,
    pub detect_only: bool,
    pub save: bool,
    pub skip_start: bool,
    pub phases: Vec<String>,
    pub port: Option<u16>,
    pub timeout: f64,
    pub ready_timeout: f64,
    pub json: bool,
}

#[derive(Clone, Debug, Default)]
struct Recipe {
    name: String,
    kind: String,
    bootstrap: Vec<String>,
    build: Vec<String>,
    test: Vec<String>,
    start: Option<String>,
    port: Option<u16>,
    readiness_path: String,
    evidence: Vec<String>,
}

impl Recipe {
    fn to_dict(&self) -> Value {
        json!({
            "name": self.name,
            "kind": self.kind,
            "bootstrap": self.bootstrap,
            "build": self.build,
            "test": self.test,
            "start": self.start,
            "port": self.port,
            "readinessPath": self.readiness_path,
            "evidence": self.evidence,
        })
    }

    fn from_dict(raw: &Value) -> Option<Self> {
        let object = raw.as_object()?;
        let name = object
            .get("name")
            .or_else(|| object.get("appLabel"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())?;
        let kind = object
            .get("kind")
            .or_else(|| object.get("appKind"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .unwrap_or("unknown");
        let start = object
            .get("start")
            .or_else(|| object.get("startCommand"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|start| !start.is_empty())
            .map(str::to_owned);
        let port = object
            .get("port")
            .or_else(|| object.get("startPort"))
            .and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            })
            .and_then(|value| u16::try_from(value).ok())
            .filter(|port| *port > 0);
        let readiness_path = object
            .get("readinessPath")
            .or_else(|| object.get("readiness_path"))
            .and_then(Value::as_str)
            .filter(|path| path.starts_with('/'))
            .unwrap_or("/")
            .to_owned();
        let strings = |key: &str, aliases: &[&str]| -> Vec<String> {
            let value = object
                .get(key)
                .or_else(|| aliases.iter().find_map(|alias| object.get(*alias)));
            let mut values = Vec::new();
            match value {
                Some(Value::String(text)) => values.push(text.clone()),
                Some(Value::Array(items)) => {
                    for item in items {
                        if let Some(text) = item.as_str() {
                            values.push(text.to_owned());
                        }
                    }
                }
                _ => {}
            }
            values
                .into_iter()
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
                .collect()
        };
        Some(Self {
            name: name.to_owned(),
            kind: kind.to_owned(),
            bootstrap: strings("bootstrap", &["installCommands"]),
            build: strings("build", &["buildCommands"]),
            test: strings("test", &["testCommands"]),
            start,
            port,
            readiness_path,
            evidence: strings("evidence", &[]),
        })
    }
}

fn read_text(root: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(root.join(name)).ok()?;
    Some(text.trim_start_matches('\u{feff}').to_owned())
}

fn read_package_json(root: &Path) -> Option<Value> {
    let text = read_text(root, "package.json")?;
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Some(value),
        _ => None,
    }
}

fn detect_package_manager(root: &Path) -> Option<&'static str> {
    const LOCKFILES: [(&str, &str); 8] = [
        ("pnpm-lock.yaml", "pnpm"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npm"),
        ("uv.lock", "uv"),
        ("poetry.lock", "poetry"),
        ("Pipfile.lock", "pipenv"),
    ];
    LOCKFILES
        .iter()
        .find(|(file, _)| root.join(file).exists())
        .map(|(_, manager)| *manager)
}

fn first_existing<'a>(root: &Path, names: &'a [&'a str]) -> Option<&'a str> {
    names.iter().copied().find(|name| root.join(name).exists())
}

fn infer_port_from_command(command: &str) -> Option<u16> {
    let long = Regex::new(r"(?:--port|-p)\s+(\d{2,5})").ok()?;
    let env = Regex::new(r"\bPORT=(\d{2,5})\b").ok()?;
    let captures = long.captures(command).or_else(|| env.captures(command))?;
    captures.get(1)?.as_str().parse().ok()
}

fn dedupe(values: Vec<Option<String>>) -> Vec<String> {
    let mut out = Vec::new();
    for value in values.into_iter().flatten() {
        let value = value.trim().to_owned();
        if !value.is_empty() && !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

fn script_runner(package_manager: Option<&str>, entry: &str) -> String {
    match package_manager {
        Some("pnpm") => format!("pnpm {entry}"),
        Some("bun") => format!("bun run {entry}"),
        Some("yarn") => format!("yarn {entry}"),
        _ => format!("npm run {entry}"),
    }
}

fn detect_node_recipe(root: &Path, package: &Value) -> Recipe {
    let mut scripts = std::collections::BTreeMap::new();
    if let Some(object) = package.get("scripts").and_then(Value::as_object) {
        for (name, value) in object {
            if let Some(text) = value.as_str() {
                scripts.insert(name.clone(), text.to_owned());
            }
        }
    }
    let mut deps = std::collections::BTreeSet::new();
    for section in ["dependencies", "devDependencies"] {
        if let Some(object) = package.get(section).and_then(Value::as_object) {
            deps.extend(object.keys().cloned());
        }
    }
    let package_manager = detect_package_manager(root);
    let frameworks: [(&[&str], &str, &str, Option<u16>); 6] = [
        (&["next"], "nextjs", "Next.js", Some(3000)),
        (&["@sveltejs/kit"], "sveltekit", "SvelteKit", Some(5173)),
        (&["astro"], "astro", "Astro", Some(4321)),
        (
            &["@remix-run/dev", "@remix-run/react"],
            "remix",
            "Remix",
            Some(3000),
        ),
        (&["react-scripts"], "cra", "Create React App", Some(3000)),
        (&["vite"], "vite", "Vite", Some(5173)),
    ];
    let (kind, label, default_port) = frameworks
        .iter()
        .find(|(names, _, _, _)| names.iter().any(|name| deps.contains(*name)))
        .map(|(_, kind, label, port)| (*kind, *label, *port))
        .unwrap_or(("node", "Node.js app", None));
    let runners = |names: &[&str]| -> Vec<String> {
        dedupe(
            names
                .iter()
                .filter(|name| scripts.contains_key(**name))
                .map(|name| Some(script_runner(package_manager, name)))
                .collect(),
        )
    };
    let start_script = ["dev", "start"]
        .into_iter()
        .find(|name| scripts.contains_key(*name));
    let start = start_script.map(|name| script_runner(package_manager, name));
    let port = start_script
        .and_then(|name| scripts.get(name))
        .and_then(|command| infer_port_from_command(command))
        .or(default_port);
    let install = match package_manager {
        Some("pnpm") => "pnpm install",
        Some("bun") => "bun install",
        Some("yarn") => "yarn install",
        _ => "npm install",
    };
    let script_names: Vec<&str> = scripts.keys().map(String::as_str).collect();
    let mut evidence = vec!["Detected package.json".to_owned()];
    if let Some(manager) = package_manager {
        evidence.push(format!("Package manager: {manager}"));
    }
    evidence.push(format!(
        "Scripts: {}",
        if script_names.is_empty() {
            "(none)".to_owned()
        } else {
            script_names.join(", ")
        }
    ));
    Recipe {
        name: label.to_owned(),
        kind: kind.to_owned(),
        bootstrap: vec![install.to_owned()],
        build: runners(&["build", "typecheck"]),
        test: runners(&["test", "check", "lint"]),
        start,
        port,
        readiness_path: "/".to_owned(),
        evidence,
    }
}

fn detect_python_recipe(root: &Path) -> Option<Recipe> {
    let pyproject = read_text(root, "pyproject.toml");
    let requirements = read_text(root, "requirements.txt");
    let manage_py = root.join("manage.py").exists();
    if pyproject.is_none()
        && requirements.is_none()
        && !manage_py
        && !root.join("setup.py").exists()
    {
        return None;
    }
    let lower = format!(
        "{}\n{}",
        pyproject.as_deref().unwrap_or_default(),
        requirements.as_deref().unwrap_or_default()
    )
    .to_lowercase();
    let install = match detect_package_manager(root) {
        Some("uv") => "uv sync".to_owned(),
        Some("poetry") => "poetry install".to_owned(),
        Some("pipenv") => "pipenv install".to_owned(),
        _ => {
            if pyproject.is_some() && requirements.is_none() {
                "pip install -e .".to_owned()
            } else {
                "pip install -r requirements.txt".to_owned()
            }
        }
    };
    let pytest_or_empty = if root.join("tests").exists() {
        vec!["pytest".to_owned()]
    } else {
        Vec::new()
    };
    if manage_py || lower.contains("django") {
        let mut evidence = vec![if manage_py {
            "Detected manage.py".to_owned()
        } else {
            "Detected Django dependency".to_owned()
        }];
        if pyproject.is_some() {
            evidence.push("Detected pyproject.toml".to_owned());
        }
        return Some(Recipe {
            name: "Django app".to_owned(),
            kind: "django".to_owned(),
            bootstrap: vec![install],
            build: Vec::new(),
            test: vec!["python manage.py test".to_owned()],
            start: Some("python manage.py runserver 0.0.0.0:8000".to_owned()),
            port: Some(8000),
            readiness_path: "/".to_owned(),
            evidence,
        });
    }
    if lower.contains("fastapi") || lower.contains("uvicorn") {
        let entry = first_existing(root, &["main.py", "app.py"]).unwrap_or("main.py");
        let module = entry.strip_suffix(".py").unwrap_or(entry);
        return Some(Recipe {
            name: "FastAPI app".to_owned(),
            kind: "fastapi".to_owned(),
            bootstrap: vec![install],
            build: Vec::new(),
            test: pytest_or_empty,
            start: Some(format!("uvicorn {module}:app --host 0.0.0.0 --port 8000")),
            port: Some(8000),
            readiness_path: "/".to_owned(),
            evidence: vec![
                "Detected Python project".to_owned(),
                "Detected FastAPI/Uvicorn dependency".to_owned(),
            ],
        });
    }
    if lower.contains("flask") {
        let entry = first_existing(root, &["app.py", "main.py"]).unwrap_or("app.py");
        return Some(Recipe {
            name: "Flask app".to_owned(),
            kind: "flask".to_owned(),
            bootstrap: vec![install],
            build: Vec::new(),
            test: pytest_or_empty,
            start: Some(format!(
                "flask --app {entry} run --host 0.0.0.0 --port 5000"
            )),
            port: Some(5000),
            readiness_path: "/".to_owned(),
            evidence: vec![
                "Detected Python project".to_owned(),
                "Detected Flask dependency".to_owned(),
            ],
        });
    }
    Some(Recipe {
        name: "Python project".to_owned(),
        kind: "python".to_owned(),
        bootstrap: vec![install],
        build: Vec::new(),
        test: if pytest_or_empty.is_empty() {
            vec!["python -m unittest discover".to_owned()]
        } else {
            pytest_or_empty
        },
        start: None,
        port: None,
        readiness_path: "/".to_owned(),
        evidence: vec!["Detected Python project".to_owned()],
    })
}

fn detect_simple_recipe(root: &Path) -> Option<Recipe> {
    if root.join("go.mod").exists() {
        return Some(Recipe {
            name: "Go project".to_owned(),
            kind: "go".to_owned(),
            bootstrap: Vec::new(),
            build: vec!["go build ./...".to_owned()],
            test: vec!["go test ./...".to_owned()],
            start: root.join("main.go").exists().then(|| "go run .".to_owned()),
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected go.mod".to_owned()],
        });
    }
    if root.join("Cargo.toml").exists() {
        return Some(Recipe {
            name: "Rust project".to_owned(),
            kind: "rust".to_owned(),
            bootstrap: Vec::new(),
            build: vec!["cargo build".to_owned()],
            test: vec!["cargo test".to_owned()],
            start: root
                .join("src/main.rs")
                .exists()
                .then(|| "cargo run".to_owned()),
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected Cargo.toml".to_owned()],
        });
    }
    None
}

fn detect_java_recipe(root: &Path) -> Option<Recipe> {
    if root.join("pom.xml").exists() {
        return Some(Recipe {
            name: "Maven project".to_owned(),
            kind: "maven".to_owned(),
            bootstrap: Vec::new(),
            build: vec!["mvn package".to_owned()],
            test: vec!["mvn test".to_owned()],
            start: None,
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected pom.xml".to_owned()],
        });
    }
    if first_existing(root, &["build.gradle", "build.gradle.kts"]).is_some() {
        let gradle = if root.join("gradlew").exists() {
            "./gradlew"
        } else {
            "gradle"
        };
        return Some(Recipe {
            name: "Gradle project".to_owned(),
            kind: "gradle".to_owned(),
            bootstrap: Vec::new(),
            build: vec![format!("{gradle} build")],
            test: vec![format!("{gradle} test")],
            start: None,
            port: None,
            readiness_path: "/".to_owned(),
            evidence: vec!["Detected Gradle build file".to_owned()],
        });
    }
    None
}

fn detect_make_recipe(root: &Path) -> Option<Recipe> {
    let makefile = read_text(root, "Makefile")?;
    let target = Regex::new(r"^([A-Za-z0-9_.-]+):(?:\s|$)").ok()?;
    let targets: Vec<String> = makefile
        .lines()
        .filter_map(|line| target.captures(line))
        .filter_map(|captures| captures.get(1).map(|value| value.as_str().to_owned()))
        .collect();
    let pick = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .find(|name| targets.iter().any(|target| target == **name))
            .map(|name| vec![format!("make {name}")])
            .unwrap_or_default()
    };
    let bootstrap = pick(&["install", "setup", "bootstrap"]);
    let build = pick(&["build", "compile"]);
    let test = pick(&["test", "check"]);
    let start = pick(&["run", "start", "serve", "dev"]).into_iter().next();
    Some(Recipe {
        name: "Makefile-driven project".to_owned(),
        kind: "make".to_owned(),
        bootstrap,
        build,
        test,
        start,
        port: None,
        readiness_path: "/".to_owned(),
        evidence: vec![
            "Detected Makefile".to_owned(),
            format!(
                "Targets: {}",
                if targets.is_empty() {
                    "(none)".to_owned()
                } else {
                    targets.join(", ")
                }
            ),
        ],
    })
}

fn detect_compose_recipe(root: &Path) -> Option<Recipe> {
    let file = first_existing(
        root,
        &[
            "docker-compose.yml",
            "docker-compose.yaml",
            "compose.yml",
            "compose.yaml",
        ],
    )?;
    Some(Recipe {
        name: "docker-compose project".to_owned(),
        kind: "compose".to_owned(),
        bootstrap: Vec::new(),
        build: vec!["docker compose build".to_owned()],
        test: Vec::new(),
        start: Some("docker compose up".to_owned()),
        port: None,
        readiness_path: "/".to_owned(),
        evidence: vec![format!("Detected {file}")],
    })
}

fn detect_recipe(root: &Path) -> Option<Recipe> {
    if let Some(package) = read_package_json(root) {
        return Some(detect_node_recipe(root, &package));
    }
    detect_python_recipe(root)
        .or_else(|| detect_simple_recipe(root))
        .or_else(|| detect_java_recipe(root))
        .or_else(|| detect_make_recipe(root))
        .or_else(|| detect_compose_recipe(root))
}

fn manifest_path(root: &Path) -> PathBuf {
    root.join(".hermes").join("environment.json")
}

fn load_manifest(root: &Path) -> Option<Recipe> {
    let text = fs::read_to_string(manifest_path(root)).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    let value: Value = serde_json::from_str(text).ok()?;
    if !value.is_object() {
        return None;
    }
    let recipe = value.get("recipe").unwrap_or(&value);
    Recipe::from_dict(recipe)
}

fn save_manifest(root: &Path, recipe: &Recipe) -> std::io::Result<PathBuf> {
    let path = manifest_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = json!({
        "version": MANIFEST_VERSION,
        "recipe": recipe.to_dict(),
        "updatedAt": chrono::Utc::now().to_rfc3339(),
    });
    let mut text = serde_json::to_string_pretty(&payload).map_err(std::io::Error::other)?;
    text.push('\n');
    fs::write(&path, text)?;
    Ok(path)
}

fn load_or_detect(root: &Path) -> (Option<Recipe>, &'static str) {
    match load_manifest(root) {
        Some(recipe) => (Some(recipe), "manifest"),
        None => (detect_recipe(root), "detected"),
    }
}

#[derive(Clone, Debug)]
struct PhaseResult {
    phase: String,
    command: String,
    exit_code: Option<i32>,
    duration: f64,
    output_tail: String,
    timed_out: bool,
}

impl PhaseResult {
    fn ok(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out
    }

    fn to_dict(&self) -> Value {
        json!({
            "phase": self.phase,
            "command": self.command,
            "exitCode": self.exit_code,
            "duration": (self.duration * 1000.0).round() / 1000.0,
            "ok": self.ok(),
            "timedOut": self.timed_out,
            "outputTail": self.output_tail,
        })
    }
}

#[derive(Clone, Debug)]
struct ReadinessResult {
    url: String,
    ready: bool,
    status_code: Option<u16>,
    duration: f64,
    error: Option<String>,
    output_tail: String,
}

impl ReadinessResult {
    fn to_dict(&self) -> Value {
        json!({
            "url": self.url,
            "ready": self.ready,
            "statusCode": self.status_code,
            "duration": (self.duration * 1000.0).round() / 1000.0,
            "error": self.error,
            "outputTail": self.output_tail,
        })
    }
}

struct VerifyResult {
    recipe_name: String,
    phases: Vec<PhaseResult>,
    readiness: Option<ReadinessResult>,
}

impl VerifyResult {
    fn ok(&self) -> bool {
        self.phases.iter().all(PhaseResult::ok)
            && self
                .readiness
                .as_ref()
                .is_none_or(|readiness| readiness.ready)
    }

    fn to_dict(&self) -> Value {
        json!({
            "recipe": self.recipe_name,
            "ok": self.ok(),
            "phases": self.phases.iter().map(PhaseResult::to_dict).collect::<Vec<_>>(),
            "readiness": self.readiness.as_ref().map(ReadinessResult::to_dict),
        })
    }
}

fn tail(output: &str) -> String {
    let length = output.chars().count();
    if length <= TAIL_CHARS {
        return output.to_owned();
    }
    output.chars().skip(length - TAIL_CHARS).collect::<String>()
}

fn shell_command(command: &str, root: &Path) -> Command {
    #[cfg(unix)]
    let mut process = {
        let mut process = Command::new("sh");
        process.arg("-c").arg(command);
        process
    };
    #[cfg(windows)]
    let mut process = {
        let mut process = Command::new("cmd");
        process.arg("/C").arg(command);
        process
    };
    process.current_dir(root).stdin(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        process.process_group(0);
    }
    process
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: rustix::process::Signal) {
    if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
        let _ = rustix::process::kill_process_group(pid, signal);
    }
}

fn terminate_child(child: &mut Child) {
    #[cfg(unix)]
    signal_group(child.id(), rustix::process::Signal::TERM);
    #[cfg(windows)]
    {
        // `cmd /C` spawns the actual command as a child; kill the whole tree so a timed-out
        // phase cannot keep the runner blocked until the grandchild exits on its own.
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => break,
        }
    }
    #[cfg(unix)]
    signal_group(child.id(), rustix::process::Signal::KILL);
    #[cfg(not(unix))]
    let _ = child.kill();
    let _ = child.wait();
}

fn output_from_file(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn run_phase_command(phase: &str, command: &str, root: &Path, timeout: f64) -> PhaseResult {
    let started = Instant::now();
    let output_file = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(error) => {
            return PhaseResult {
                phase: phase.to_owned(),
                command: command.to_owned(),
                exit_code: None,
                duration: started.elapsed().as_secs_f64(),
                output_tail: format!("could not create output file: {error}"),
                timed_out: false,
            };
        }
    };
    let stdout = match output_file.reopen() {
        Ok(file) => file,
        Err(error) => {
            return PhaseResult {
                phase: phase.to_owned(),
                command: command.to_owned(),
                exit_code: None,
                duration: started.elapsed().as_secs_f64(),
                output_tail: format!("could not open output file: {error}"),
                timed_out: false,
            };
        }
    };
    let stderr = match stdout.try_clone() {
        Ok(file) => file,
        Err(error) => {
            return PhaseResult {
                phase: phase.to_owned(),
                command: command.to_owned(),
                exit_code: None,
                duration: started.elapsed().as_secs_f64(),
                output_tail: format!("could not clone output handle: {error}"),
                timed_out: false,
            };
        }
    };
    let mut process = shell_command(command, root);
    process
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            return PhaseResult {
                phase: phase.to_owned(),
                command: command.to_owned(),
                exit_code: None,
                duration: started.elapsed().as_secs_f64(),
                output_tail: format!("failed to start command: {error}"),
                timed_out: false,
            };
        }
    };
    let limit = Duration::from_secs_f64(timeout.max(0.0));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= limit => {
                timed_out = true;
                terminate_child(&mut child);
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let output = output_from_file(output_file.path());
    PhaseResult {
        phase: phase.to_owned(),
        command: command.to_owned(),
        exit_code: status.and_then(|status| status.code()),
        duration: started.elapsed().as_secs_f64(),
        output_tail: tail(&output),
        timed_out,
    }
}

fn compose_live_state_reason(root: &Path) -> Option<String> {
    let output = Command::new("docker")
        .args([
            "compose",
            "ps",
            "--status",
            "running",
            "--format",
            "{{.Name}}",
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("could not probe docker compose: {error}")),
    };
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr)
            .lines()
            .last()
            .unwrap_or("no output")
            .to_owned();
        return Some(format!(
            "docker compose ps failed (exit {}): {detail}",
            output.status.code().unwrap_or(-1)
        ));
    }
    let names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(format!(
            "this compose project already has running container(s): {}",
            names.join(", ")
        ))
    }
}

fn poll_readiness(url: &str, timeout: f64) -> (bool, Option<u16>, Option<String>) {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
    let stripped = url.strip_prefix("http://").unwrap_or(url);
    let (authority, path) = stripped
        .split_once('/')
        .map(|(authority, rest)| (authority, format!("/{rest}")))
        .unwrap_or((stripped, "/".to_owned()));
    let mut last_error = None;
    loop {
        if Instant::now() >= deadline {
            return (false, None, last_error);
        }
        match readiness_probe(authority, &path) {
            Ok(status) => return (true, Some(status), None),
            Err(error) => last_error = Some(error),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn readiness_probe(authority: &str, path: &str) -> Result<u16, String> {
    let address = authority
        .parse()
        .unwrap_or_else(|_| "127.0.0.1:8000".parse().expect("literal address"));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .map_err(|_| format!("could not connect to {authority}"))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|_| "failed to write readiness request".to_owned())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let status_line = response
        .lines()
        .next()
        .ok_or_else(|| "server closed without an HTTP status line".to_owned())?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err("server closed without an HTTP status line".to_owned());
    }
    let value = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "server closed without an HTTP status line".to_owned())?;
    if !(100..=599).contains(&value) {
        return Err(format!("invalid HTTP status code {value}"));
    }
    Ok(value)
}

fn run_start_phase(
    recipe: &Recipe,
    root: &Path,
    ready_timeout: f64,
    port_override: Option<u16>,
) -> ReadinessResult {
    let start = recipe.start.as_deref().unwrap_or_default();
    let port = port_override.or(recipe.port).unwrap_or(8000);
    let url = format!("http://127.0.0.1:{port}{}", recipe.readiness_path);
    let started = Instant::now();
    let output_file = tempfile::NamedTempFile::new().ok();
    let mut process = shell_command(start, root);
    if let Some(file) = output_file.as_ref().and_then(|file| file.reopen().ok())
        && let Ok(stderr) = file.try_clone()
    {
        process
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(stderr));
    }
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ReadinessResult {
                url,
                ready: false,
                status_code: None,
                duration: started.elapsed().as_secs_f64(),
                error: Some(format!("failed to start command: {error}")),
                output_tail: String::new(),
            };
        }
    };
    let (ready, status, error) = poll_readiness(&url, ready_timeout);
    terminate_child(&mut child);
    let output_tail = output_file
        .as_ref()
        .map(|file| tail(&output_from_file(file.path())))
        .unwrap_or_default();
    ReadinessResult {
        url,
        ready,
        status_code: status,
        duration: started.elapsed().as_secs_f64(),
        error,
        output_tail,
    }
}

fn run_verify(
    root: &Path,
    recipe: &Recipe,
    phases: &[String],
    phase_timeout: f64,
    ready_timeout: f64,
    skip_start: bool,
    port_override: Option<u16>,
) -> VerifyResult {
    let selected: Vec<String> = if phases.is_empty() {
        vec![
            "bootstrap".to_owned(),
            "build".to_owned(),
            "test".to_owned(),
            "start".to_owned(),
        ]
    } else {
        phases.to_vec()
    };
    let mut result = VerifyResult {
        recipe_name: recipe.name.clone(),
        phases: Vec::new(),
        readiness: None,
    };
    let mutating = selected.iter().any(|phase| phase == "build")
        || (selected.iter().any(|phase| phase == "start") && !skip_start);
    if recipe.kind == "compose"
        && mutating
        && let Some(reason) = compose_live_state_reason(root)
    {
        result.phases.push(PhaseResult {
            phase: "build".to_owned(),
            command: recipe
                .build
                .first()
                .cloned()
                .unwrap_or_else(|| "docker compose build".to_owned()),
            exit_code: Some(1),
            duration: 0.0,
            output_tail: format!(
                "Refusing to run: {reason}. `docker compose build` + `up` would replace live containers on an image-hash change, destroying any container-local state they carry. If you intend to rebuild this live deployment, run `docker compose build`/`up` yourself."
            ),
            timed_out: false,
        });
        return result;
    }
    for phase in PHASE_ORDER {
        if !selected.iter().any(|selected| selected == phase) {
            continue;
        }
        let commands = match phase {
            "bootstrap" => &recipe.bootstrap,
            "build" => &recipe.build,
            _ => &recipe.test,
        };
        for command in commands {
            let phase_result = run_phase_command(phase, command, root, phase_timeout);
            let ok = phase_result.ok();
            result.phases.push(phase_result);
            if !ok {
                return result;
            }
        }
    }
    if !skip_start
        && selected.iter().any(|phase| phase == "start")
        && recipe.start.is_some()
        && result.phases.iter().all(PhaseResult::ok)
    {
        result.readiness = Some(run_start_phase(recipe, root, ready_timeout, port_override));
    }
    result
}

fn readiness_status(readiness: &ReadinessResult) -> String {
    if readiness.ready {
        format!("ready (HTTP {})", readiness.status_code.unwrap_or(0))
    } else {
        format!(
            "not ready ({})",
            readiness.error.as_deref().unwrap_or("timeout")
        )
    }
}

fn print_human_report(recipe: &Recipe, source: &str, result: &VerifyResult) {
    println!(
        "Recipe: {} ({}) \u{2014} source: {source}",
        recipe.name, recipe.kind
    );
    println!();
    if result.phases.is_empty() {
        println!("  (no phases executed)");
    } else {
        let width = result
            .phases
            .iter()
            .map(|phase| phase.phase.len())
            .max()
            .unwrap_or(0);
        for phase in &result.phases {
            let status = if phase.ok() {
                "PASS"
            } else if phase.timed_out {
                "TIMEOUT"
            } else {
                "FAIL"
            };
            println!(
                "  {:<width$}  {:<7}  {:>6.1}s  {}",
                phase.phase,
                status,
                phase.duration,
                phase.command,
                width = width
            );
        }
    }
    if let Some(readiness) = &result.readiness {
        let start_width = result
            .phases
            .iter()
            .map(|phase| phase.phase.len())
            .max()
            .unwrap_or(5)
            .max(5);
        println!(
            "  {:<width$}  {:<7}  {:>6.1}s  {}",
            "start",
            if readiness.ready { "PASS" } else { "FAIL" },
            readiness.duration,
            recipe.start.as_deref().unwrap_or(""),
            width = start_width
        );
        println!();
        println!(
            "Readiness: {} -> {}",
            readiness.url,
            readiness_status(readiness)
        );
    }
    let failed: Vec<&PhaseResult> = result.phases.iter().filter(|phase| !phase.ok()).collect();
    println!();
    println!("Result: {}", if result.ok() { "OK" } else { "FAILED" });
    for phase in failed {
        println!("\n--- output tail: {} ({}) ---", phase.phase, phase.command);
        println!("{}", phase.output_tail.trim_end());
    }
    if let Some(readiness) = &result.readiness
        && !readiness.ready
        && !readiness.output_tail.trim().is_empty()
    {
        println!("\n--- output tail: start ---");
        println!("{}", readiness.output_tail.trim_end());
    }
}

/// Fold `detect_project_facts` verify commands into a detected recipe (best-effort union).
/// Never applied to a saved manifest — the user-edited manifest is the source of truth.
fn merge_project_facts_commands(root: &Path, recipe: &mut Recipe) {
    let facts = hermes_runtime::coding_context::detect_project_facts(root);
    let mut existing: std::collections::BTreeSet<String> = recipe
        .bootstrap
        .iter()
        .chain(&recipe.build)
        .chain(&recipe.test)
        .map(|command| command.trim().to_owned())
        .filter(|command| !command.is_empty())
        .collect();
    for command in facts.verify_commands {
        let command = command.trim().to_owned();
        if !command.is_empty() && existing.insert(command.clone()) {
            recipe.test.push(command);
        }
    }
}

/// Run `hermes verify`; returns the process exit code.
pub fn run(args: VerifyArgs) -> i32 {
    let root = args.path.clone().unwrap_or_else(|| PathBuf::from("."));
    let root = match fs::canonicalize(&root) {
        Ok(path) if path.is_dir() => path,
        _ => {
            eprintln!("error: not a directory: {}", root.display());
            return 2;
        }
    };
    let (recipe, source) = load_or_detect(&root);
    let Some(mut recipe) = recipe else {
        if args.json {
            println!(
                "{}",
                json!({"ok": false, "error": "no-recipe", "root": root.display().to_string()})
            );
        } else {
            eprintln!(
                "No recognizable project found at {}.\nCreate {} to define a recipe manually.",
                root.display(),
                manifest_path(&root).display()
            );
        }
        return 1;
    };
    if source == "detected" {
        merge_project_facts_commands(&root, &mut recipe);
    }
    if let Some(port) = args.port {
        recipe.port = Some(port);
    }
    if args.save {
        match save_manifest(&root, &recipe) {
            Ok(path) => {
                if !args.json {
                    println!("Saved manifest: {}", path.display());
                }
            }
            Err(error) => {
                eprintln!("error: could not save manifest: {error}");
                return 1;
            }
        }
    }
    if args.detect_only {
        let payload = json!({"source": source, "recipe": recipe.to_dict()});
        if args.json {
            println!("{}", payload);
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
            );
        }
        return 0;
    }
    let result = run_verify(
        &root,
        &recipe,
        &args.phases,
        args.timeout,
        args.ready_timeout,
        args.skip_start,
        args.port,
    );
    // Record the completed run in the verification ledger (fail-silent, never changes exit code).
    if let Ok(profile) = std::env::var("HERMES_HOME") {
        let partial = args.skip_start || !args.phases.is_empty();
        let mut tails: Vec<String> = result
            .phases
            .iter()
            .filter(|phase| !phase.output_tail.trim().is_empty())
            .map(|phase| format!("[{}] {}\n{}", phase.phase, phase.command, phase.output_tail))
            .collect();
        if let Some(readiness) = &result.readiness {
            tails.push(format!(
                "[start] {} -> {}",
                recipe.start.as_deref().unwrap_or_default(),
                readiness_status(readiness)
            ));
        }
        let session_id = std::env::var("HERMES_SESSION_ID").unwrap_or_default();
        let _ = hermes_sqlite::verification_evidence::record_verify_run(
            Path::new(&profile),
            &root,
            &session_id,
            result.ok(),
            if partial { "targeted" } else { "full" },
            &tails.join("\n"),
        );
    }
    if args.json {
        let mut payload = result.to_dict();
        if let Some(object) = payload.as_object_mut() {
            object.insert("source".to_owned(), Value::String(source.to_owned()));
        }
        println!("{}", payload);
    } else {
        print_human_report(&recipe, source, &result);
    }
    if result.ok() { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_round_trips_camel_case_aliases() {
        let value = json!({
            "name": "Fake",
            "appKind": "custom",
            "installCommands": ["echo install"],
            "buildCommands": "echo build",
            "testCommands": ["echo test"],
            "startCommand": "echo serve",
            "startPort": "9000",
            "readiness_path": "/health",
            "evidence": ["e1"]
        });
        let recipe = Recipe::from_dict(&value).unwrap();
        assert_eq!(recipe.name, "Fake");
        assert_eq!(recipe.kind, "custom");
        assert_eq!(recipe.bootstrap, vec!["echo install"]);
        assert_eq!(recipe.build, vec!["echo build"]);
        assert_eq!(recipe.port, Some(9000));
        assert_eq!(recipe.readiness_path, "/health");
        let round_trip = Recipe::from_dict(&recipe.to_dict()).unwrap();
        assert_eq!(round_trip.to_dict(), recipe.to_dict());
    }

    #[test]
    fn port_inference_matches_upstream_patterns() {
        assert_eq!(infer_port_from_command("vite --port 4321"), Some(4321));
        assert_eq!(infer_port_from_command("PORT=8080 node app.js"), Some(8080));
        assert_eq!(infer_port_from_command("vite"), None);
    }

    #[test]
    fn detected_recipe_merges_project_facts_verify_commands_without_duplicates() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"echo test","lint":"echo lint"}}"#,
        )
        .unwrap();
        fs::write(root.join("pytest.ini"), "[pytest]\n").unwrap();
        fs::write(root.join("Makefile"), "check:\n\techo check\n").unwrap();
        let (recipe, source) = load_or_detect(root);
        assert_eq!(source, "detected");
        let mut recipe = recipe.unwrap();
        merge_project_facts_commands(root, &mut recipe);
        let joined = recipe.test.join(" | ");
        assert!(joined.contains("npm run test"), "{joined}");
        assert!(joined.contains("npm run lint"), "{joined}");
        assert!(joined.contains("pytest"), "{joined}");
        assert!(joined.contains("make check"), "{joined}");
        assert_eq!(
            recipe
                .test
                .iter()
                .filter(|cmd| *cmd == "npm run test")
                .count(),
            1,
            "{joined}"
        );
    }

    #[test]
    fn readiness_probe_treats_http_error_status_as_ready_and_rejects_garbage() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 256];
            let _ = std::io::Read::read(&mut stream, &mut buffer);
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let (ready, status, error) = poll_readiness(&format!("http://{address}/health"), 2.0);
        server.join().unwrap();
        assert!(ready);
        assert_eq!(status, Some(503));
        assert!(error.is_none());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 256];
            let _ = std::io::Read::read(&mut stream, &mut buffer);
            let _ = std::io::Write::write_all(
                &mut stream,
                b"NOTHTTP 200 OK\r\nContent-Length: 0\r\n\r\n",
            );
        });
        let error = readiness_probe(&address.to_string(), "/").unwrap_err();
        server.join().unwrap();
        assert!(error.contains("status line"), "{error}");
    }
}
