//! Service definition renderers: systemd unit, launchd plist, s6 longrun slot and Windows
//! Scheduled Task launchers. They mirror upstream shapes closely enough for inspection and tests,
//! while every environment value is escaped for its target syntax.

use super::paths::ServiceContext;

pub fn systemd_unit(ctx: &ServiceContext) -> String {
    let mut env_lines = vec![
        format!("Environment=\"PATH={}\"", systemd_escape(&ctx.path_env)),
        format!(
            "Environment=\"HERMES_HOME={}\"",
            systemd_escape(&ctx.profile_home())
        ),
        "Environment=\"HERMES_SUPERVISED_CHILD=1\"".to_owned(),
    ];
    env_lines.extend(
        environment_pairs(ctx)
            .into_iter()
            .map(|(key, value)| format!("Environment=\"{key}={}\"", systemd_escape(&value))),
    );
    let exec = ctx
        .gateway_command(false)
        .iter()
        .map(|part| systemd_escape(part))
        .collect::<Vec<_>>()
        .join(" ");
    let identity = if ctx.system {
        ctx.run_as_user
            .as_deref()
            .map(str::trim)
            .filter(|user| !user.is_empty())
            .map(|user| format!("User={user}\n"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let wanted_by = if ctx.system {
        "multi-user.target"
    } else {
        "default.target"
    };
    format!(
        "[Unit]\nDescription=Hermes Agent Gateway - Messaging Platform Integration\nAfter=network-online.target\nWants=network-online.target\nStartLimitIntervalSec=0\n\n[Service]\nType=simple\n{identity}ExecStart={exec}\nWorkingDirectory={}\n{}\nRestart=always\nRestartSec=5\nSuccessExitStatus=75\nRestartForceExitStatus=75\nRestartPreventExitStatus=78\nKillMode=mixed\nKillSignal=SIGTERM\nTimeoutStopSec=60\nStandardOutput=journal\nStandardError=journal\n\n[Install]\nWantedBy={wanted_by}\n",
        ctx.profile_home(),
        env_lines.join("\n")
    )
}

pub fn launchd_plist(ctx: &ServiceContext) -> String {
    let program_arguments = ctx
        .gateway_command(false)
        .into_iter()
        .map(|part| format!("        <string>{}</string>", xml_escape(&part)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut env_entries = vec![
        ("PATH".to_owned(), ctx.path_env.clone()),
        ("HERMES_HOME".to_owned(), ctx.profile_home()),
        ("HERMES_SUPERVISED_CHILD".to_owned(), "1".to_owned()),
    ];
    env_entries.extend(environment_pairs(ctx));
    let env_xml = env_entries
        .into_iter()
        .map(|(key, value)| {
            format!(
                "        <key>{}</key>\n        <string>{}</string>",
                xml_escape(&key),
                xml_escape(&value)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let stdout = ctx.profile_root.join("logs").join("gateway.log");
    let stderr = ctx.profile_root.join("logs").join("gateway.error.log");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n    <key>Label</key>\n    <string>{}</string>\n\n    <key>ProgramArguments</key>\n    <array>\n{program_arguments}\n    </array>\n\n    <key>WorkingDirectory</key>\n    <string>{}</string>\n\n    <key>EnvironmentVariables</key>\n    <dict>\n{env_xml}\n    </dict>\n\n    <key>LimitLoadToSessionType</key>\n    <array>\n        <string>Aqua</string>\n        <string>Background</string>\n    </array>\n\n    <key>RunAtLoad</key>\n    <true/>\n\n    <key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>\n\n    <key>ThrottleInterval</key>\n    <integer>30</integer>\n\n    <key>ExitTimeOut</key>\n    <integer>60</integer>\n\n    <key>StandardOutPath</key>\n    <string>{}</string>\n\n    <key>StandardErrorPath</key>\n    <string>{}</string>\n</dict>\n</plist>\n",
        xml_escape(&ctx.launchd_label()),
        xml_escape(&ctx.profile_home()),
        xml_escape(&stdout.display().to_string()),
        xml_escape(&stderr.display().to_string()),
    )
}

pub fn s6_run_script(ctx: &ServiceContext) -> String {
    let command = ctx
        .gateway_command(true)
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![
        "#!/command/with-contenv sh".to_owned(),
        "# shellcheck shell=sh".to_owned(),
        "set -e".to_owned(),
        format!("export HERMES_HOME={}", shell_quote(&ctx.profile_home())),
        "export HERMES_SUPERVISED_CHILD=1".to_owned(),
        "export HERMES_S6_SUPERVISED_CHILD=1".to_owned(),
        format!("cd {}", shell_quote(&ctx.profile_home())),
    ];
    for (key, value) in environment_pairs(ctx) {
        lines.push(format!("export {key}={}", shell_quote(&value)));
    }
    lines.push(format!("[ \"$(id -u)\" = 0 ] || exec {command}"));
    lines.push(format!("exec s6-setuidgid hermes {command}"));
    lines.join("\n") + "\n"
}

pub fn s6_finish_script() -> String {
    "#!/command/with-contenv sh\n# shellcheck shell=sh\n# $1 = exit code from the run script.\n# Exit 78 (EX_CONFIG) and exit 0 (clean stop) must not restart.\nif [ \"$1\" = \"78\" ]; then\n  exit 125\nfi\nif [ \"$1\" = \"0\" ]; then\n  exit 125\nfi\nexit 0\n"
        .to_owned()
}

pub fn s6_log_run_script(ctx: &ServiceContext) -> String {
    let profile = ctx
        .profile
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or("default");
    let log_dir = format!("${{HERMES_HOME:=/opt/data}}/logs/gateways/{profile}");
    format!(
        "#!/command/with-contenv sh\n# shellcheck shell=sh\n: \"${{HERMES_HOME:=/opt/data}}\"\nlog_dir=\"{log_dir}\"\nif [ \"$(id -u)\" = 0 ]; then\n  s6-setuidgid hermes mkdir -p \"$log_dir\"\n  s6-setuidgid hermes rm -f \"$log_dir/lock\"\nelse\n  mkdir -p \"$log_dir\"\n  rm -f \"$log_dir/lock\"\nfi\n[ \"$(id -u)\" = 0 ] || exec s6-log 1 n10 s1000000 T \"$log_dir\"\nexec s6-setuidgid hermes s6-log 1 n10 s1000000 T \"$log_dir\"\n"
    )
}

pub fn windows_cmd_script(ctx: &ServiceContext) -> String {
    let command = ctx
        .gateway_command(false)
        .iter()
        .map(|part| windows_quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![
        "@echo off".to_owned(),
        "rem Hermes Agent Gateway - Messaging Platform Integration".to_owned(),
        format!("cd /d {}", windows_quote(&ctx.profile_home())),
        format!("set \"HERMES_HOME={}\"", ctx.profile_home()),
        "set \"HERMES_SUPERVISED_CHILD=1\"".to_owned(),
        "set \"HERMES_GATEWAY_DETACHED=1\"".to_owned(),
    ];
    for (key, value) in environment_pairs(ctx) {
        lines.push(format!("set \"{key}={value}\""));
    }
    lines.push(command);
    lines.push("exit /b 0".to_owned());
    lines.join("\r\n") + "\r\n"
}

pub fn windows_vbs_script(ctx: &ServiceContext) -> String {
    let command_line = ctx
        .gateway_command(false)
        .iter()
        .map(|part| windows_quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![
        "' Hermes Agent Gateway - Messaging Platform Integration".to_owned(),
        "Option Explicit".to_owned(),
        "Dim sh, env, code".to_owned(),
        "Set sh = CreateObject(\"WScript.Shell\")".to_owned(),
        "Set env = sh.Environment(\"PROCESS\")".to_owned(),
        format!(
            "env.Item(\"HERMES_HOME\") = {}",
            vbs_quote(&ctx.profile_home())
        ),
        "env.Item(\"HERMES_SUPERVISED_CHILD\") = \"1\"".to_owned(),
        "env.Item(\"HERMES_GATEWAY_DETACHED\") = \"1\"".to_owned(),
    ];
    for (key, value) in environment_pairs(ctx) {
        lines.push(format!(
            "env.Item({}) = {}",
            vbs_quote(&key),
            vbs_quote(&value)
        ));
    }
    lines.push(format!(
        "sh.CurrentDirectory = {}",
        vbs_quote(&ctx.profile_home())
    ));
    lines.push(format!(
        "code = sh.Run({}, 0, True)",
        vbs_quote(&command_line)
    ));
    lines.push("If code = 78 Then code = 0".to_owned());
    lines.push("WScript.Quit code".to_owned());
    lines.join("\r\n") + "\r\n"
}

/// Startup-folder fallback launcher: chains the console-less `.vbs` with `wscript.exe`, quitting
/// silently when the target disappeared (upstream `_build_startup_launcher`).
pub fn windows_startup_launcher(ctx: &ServiceContext) -> String {
    let target = ctx.windows_vbs_path().display().to_string();
    let command = format!("wscript.exe \"{}\"", target.replace('"', "\"\""));
    let lines = [
        "' Hermes Agent Gateway - Messaging Platform Integration".to_owned(),
        "Option Explicit".to_owned(),
        "Dim fso, sh, target".to_owned(),
        format!("target = {}", vbs_quote(&target)),
        "Set fso = CreateObject(\"Scripting.FileSystemObject\")".to_owned(),
        "If Not fso.FileExists(target) Then WScript.Quit 0".to_owned(),
        "Set sh = CreateObject(\"WScript.Shell\")".to_owned(),
        format!("sh.Run {}, 0, False", vbs_quote(&command)),
    ];
    lines.join("\r\n") + "\r\n"
}

pub fn windows_task_xml(ctx: &ServiceContext) -> String {
    let user = windows_task_user();
    let user_principal = user
        .map(|user| format!("\n      <UserId>{}</UserId>", xml_escape(&user)))
        .unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task version=\"1.4\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n  <RegistrationInfo>\n    <Description>Hermes Agent Gateway - Messaging Platform Integration</Description>\n  </RegistrationInfo>\n  <Triggers>\n    <LogonTrigger>\n      <Enabled>true</Enabled>\n      <Delay>PT30S</Delay>\n    </LogonTrigger>\n  </Triggers>\n  <Principals>\n    <Principal id=\"Author\">{user_principal}\n      <LogonType>InteractiveToken</LogonType>\n      <RunLevel>LeastPrivilege</RunLevel>\n    </Principal>\n  </Principals>\n  <Settings>\n    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n    <AllowHardTerminate>true</AllowHardTerminate>\n    <StartWhenAvailable>true</StartWhenAvailable>\n    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n    <AllowStartOnDemand>true</AllowStartOnDemand>\n    <Enabled>true</Enabled>\n    <RunOnlyIfIdle>false</RunOnlyIfIdle>\n    <WakeToRun>false</WakeToRun>\n    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n    <Priority>7</Priority>\n    <RestartOnFailure>\n      <Interval>PT1M</Interval>\n      <Count>999</Count>\n    </RestartOnFailure>\n  </Settings>\n  <Actions Context=\"Author\">\n    <Exec>\n      <Command>wscript.exe</Command>\n      <Arguments>//B //Nologo \"{}\"</Arguments>\n    </Exec>\n  </Actions>\n</Task>\n",
        xml_escape(&ctx.windows_vbs_path().display().to_string())
    )
}

fn windows_task_user() -> Option<String> {
    let username = std::env::var("USERNAME")
        .ok()
        .or_else(|| std::env::var("USER").ok())
        .or_else(|| std::env::var("LOGNAME").ok())?;
    if username.contains('\\') {
        return Some(username);
    }
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => Some(format!("{domain}\\{username}")),
        _ => Some(username),
    }
}

fn environment_pairs(ctx: &ServiceContext) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = ctx
        .overlay
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    pairs.sort();
    pairs
}

fn systemd_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn windows_quote(value: &str) -> String {
    if value.is_empty() || value.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        value.to_owned()
    }
}

fn vbs_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_service::paths::{ServiceBackend, TargetOs};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn ctx(backend: ServiceBackend) -> ServiceContext {
        let root = PathBuf::from("/srv/hermes");
        let profile = root.join("profiles").join("ops");
        ServiceContext {
            backend,
            os: TargetOs::MacOs,
            system: false,
            run_as_user: None,
            state_root: root,
            profile_root: profile,
            profile: Some("ops".to_owned()),
            account_home: PathBuf::from("/home/ops"),
            executable: PathBuf::from("/opt/hermes/bin/hermes"),
            xdg_config_home: None,
            appdata: None,
            s6_scandir: PathBuf::from("/run/hermes-service"),
            s6_static_scandir: PathBuf::from("/run/service"),
            uid: Some(501),
            path_env: "/opt/hermes/bin:/usr/bin:/bin".to_owned(),
            overlay: BTreeMap::from([
                ("HERMES_MANAGED".to_owned(), "nixos".to_owned()),
                (
                    "HERMES_BUNDLED_PLUGINS".to_owned(),
                    "/opt/share/hermes/plugins".to_owned(),
                ),
            ]),
        }
    }

    #[test]
    fn systemd_unit_carries_paths_env_overlay_and_restart_policy() {
        let system_ctx = ctx(ServiceBackend::Systemd);
        let profile_home = system_ctx.profile_home();
        let unit = systemd_unit(&system_ctx);
        assert!(unit.contains(
            "ExecStart=/opt/hermes/bin/hermes --state-dir /srv/hermes --profile ops gateway run"
        ));
        assert!(unit.contains(&format!("WorkingDirectory={profile_home}")));
        let escaped_home = systemd_escape(&profile_home);
        assert!(unit.contains(&format!("Environment=\"HERMES_HOME={escaped_home}\"")));
        assert!(unit.contains("Environment=\"HERMES_MANAGED=nixos\""));
        assert!(unit.contains("Environment=\"HERMES_BUNDLED_PLUGINS=/opt/share/hermes/plugins\""));
        assert!(unit.contains("RestartPreventExitStatus=78"));
        assert!(unit.contains("SuccessExitStatus=75"));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(!unit.contains("--replace"));

        let mut system = ctx(ServiceBackend::Systemd);
        system.system = true;
        system.run_as_user = Some("ops".to_owned());
        let unit = systemd_unit(&system);
        assert!(unit.contains("User=ops"));
        assert!(unit.contains("WantedBy=multi-user.target"));
    }

    #[test]
    fn launchd_plist_and_windows_definitions_escape_and_reference_logs() {
        let launchd_ctx = ctx(ServiceBackend::Launchd);
        let profile_home = launchd_ctx.profile_home();
        let log_path = launchd_ctx
            .profile_root
            .join("logs")
            .join("gateway.log")
            .display()
            .to_string();
        let plist = launchd_plist(&launchd_ctx);
        assert!(plist.contains("<string>ai.hermes.gateway-ops</string>"));
        assert!(plist.contains("<key>HERMES_HOME</key>"));
        assert!(plist.contains(&format!("<string>{profile_home}</string>")));
        assert!(plist.contains("<key>KeepAlive</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(plist.contains(&log_path));
        assert!(plist.contains("<key>HERMES_MANAGED</key>"));

        let cmd = windows_cmd_script(&ctx(ServiceBackend::Windows));
        assert!(cmd.contains(&format!("set \"HERMES_HOME={profile_home}\"")));
        assert!(cmd.contains("--state-dir /srv/hermes --profile ops gateway run"));
        assert!(cmd.contains("\r\n"));

        let vbs = windows_vbs_script(&ctx(ServiceBackend::Windows));
        assert!(vbs.contains(&format!("env.Item(\"HERMES_HOME\") = \"{profile_home}\"")));
        assert!(vbs.contains("If code = 78 Then code = 0"));

        let xml = windows_task_xml(&ctx(ServiceBackend::Windows));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<Command>wscript.exe</Command>"));
        assert!(xml.contains("Hermes_Gateway_ops.vbs"));
    }

    #[test]
    fn s6_slot_scripts_use_the_supervisor_sentinels_and_finish_contract() {
        let ctx = ctx(ServiceBackend::S6);
        let run = s6_run_script(&ctx);
        assert!(run.contains("export HERMES_S6_SUPERVISED_CHILD=1"));
        assert!(run.contains("export HERMES_SUPERVISED_CHILD=1"));
        assert!(run.contains("exec s6-setuidgid hermes"));
        assert!(run.contains("'gateway' 'run' '--replace'"));
        assert!(run.contains("HERMES_MANAGED='nixos'"));

        let finish = s6_finish_script();
        let harness = tempfile::tempdir().unwrap();
        let script = harness.path().join("finish");
        std::fs::write(&script, &finish).unwrap();
        for (code, expected) in [("0", 125), ("78", 125), ("1", 0), ("137", 0)] {
            let status = std::process::Command::new("sh")
                .arg(&script)
                .arg(code)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(expected), "exit {code}");
        }

        let log_run = s6_log_run_script(&ctx);
        assert!(log_run.contains("logs/gateways/ops"));
        assert!(log_run.contains("s6-log 1 n10 s1000000 T"));
    }
}
