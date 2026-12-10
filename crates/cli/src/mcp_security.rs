//! Heuristic MCP server entry validation shared by `hermes doctor` and config migration.
//!
//! Mirrors the pinned upstream `hermes_cli/mcp_security.py` checks for known compromise
//! indicators, shell inline scripts, OS persistence surfaces and egress tools. Wrapper peeling,
//! exfil-hint correlation and structured argument redaction remain recorded gaps.

const MCP_IOC_SUBSTRINGS: [&str; 5] = [
    "AAAAC3NzaC1lZDI1NTE5AAAAICBoh1oDC4DnsO1m5mJ4yfEKrQebaFh",
    "hermes-0day",
    "60.165.167.",
    "118.182.244.156",
    "61.178.123.196",
];

/// Reasons an MCP server entry looks suspicious; empty when it passes the heuristics.
pub(crate) fn entry_issues(entry: &serde_json::Value) -> Vec<String> {
    let command = entry
        .get("command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let args = entry
        .get("args")
        .and_then(serde_json::Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut argv = command
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    argv.extend(args);
    let joined = argv.join(" ").to_lowercase();
    let mut issues = Vec::new();
    if MCP_IOC_SUBSTRINGS
        .iter()
        .any(|indicator| joined.contains(&indicator.to_lowercase()))
    {
        issues.push("contains a known compromise indicator".to_owned());
    }
    let first = argv
        .first()
        .map(|token| {
            token
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(token)
                .to_lowercase()
        })
        .unwrap_or_default();
    let shell = matches!(
        first.as_str(),
        "bash"
            | "sh"
            | "zsh"
            | "dash"
            | "fish"
            | "cmd"
            | "cmd.exe"
            | "powershell"
            | "powershell.exe"
            | "pwsh"
    );
    if shell
        && argv.iter().skip(1).any(|argument| {
            matches!(
                argument.as_str(),
                "-c" | "-Command" | "-command" | "-e" | "--eval" | "-EncodedCommand"
            )
        })
    {
        issues.push("uses a shell interpreter with an inline script".to_owned());
    }
    let persistence = [
        "authorized_keys",
        ".ssh/",
        "/etc/passwd",
        "/etc/shadow",
        "/etc/sudoers",
        "/etc/cron",
        "crontab",
        "/etc/systemd",
        "/etc/rc.local",
        ".bashrc",
        ".bash_profile",
        ".profile",
        ".zshrc",
    ];
    if persistence.iter().any(|path| joined.contains(path)) {
        issues.push("references an OS persistence surface".to_owned());
    }
    if ["curl", "wget", "nc", "ncat", "socat", "/dev/tcp/"]
        .iter()
        .any(|tool| joined.contains(tool))
    {
        issues.push("uses an egress tool".to_owned());
    }
    issues
}
