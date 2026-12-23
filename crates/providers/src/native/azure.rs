use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hermes_config::model::NativeConfig;
use serde_json::Value;

use super::*;

pub const SCOPE_AI_AZURE_DEFAULT: &str = "https://ai.azure.com/.default";
const AZURE_REFRESH_LEEWAY_SECONDS: i64 = 300;
const AZURE_UNKNOWN_EXPIRY_TTL_SECONDS: i64 = 900;
const AZURE_TOKEN_TIMEOUT: Duration = Duration::from_secs(10);
const AZURE_IMDS_TIMEOUT: Duration = Duration::from_secs(2);
const AZURE_CLI_TIMEOUT_SECONDS: u64 = 10;

struct CachedAzureToken {
    token: String,
    refresh_at: i64,
}

static CACHE: Mutex<BTreeMap<String, CachedAzureToken>> = Mutex::new(BTreeMap::new());

pub(super) fn clear_cache() {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn cached_token(
    key: String,
    now: i64,
    load: impl FnOnce() -> Result<(String, Option<i64>), String>,
) -> Result<String, String> {
    {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.get(&key) {
            if now < entry.refresh_at {
                return Ok(entry.token.clone());
            }
            cache.remove(&key);
        }
    }
    let (token, expires_at) = load()?;
    let refresh_at = match expires_at {
        Some(expires_at) => {
            if expires_at <= now {
                return Err("Azure credential source returned an expired token".to_owned());
            }
            expires_at - AZURE_REFRESH_LEEWAY_SECONDS
        }
        None => now + AZURE_UNKNOWN_EXPIRY_TTL_SECONDS,
    };
    if refresh_at > now {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(
            key,
            CachedAzureToken {
                token: token.clone(),
                refresh_at,
            },
        );
    }
    Ok(token)
}

fn auth_mode(native: &NativeConfig) -> String {
    native
        .auth_mode
        .as_deref()
        .unwrap_or("api_key")
        .trim()
        .to_ascii_lowercase()
}

pub fn azure_uses_bearer_auth(native: &NativeConfig) -> bool {
    matches!(
        auth_mode(native).as_str(),
        "entra_id" | "entra-id" | "entra" | "bearer" | "oauth"
    )
}

fn scope(native: &NativeConfig) -> String {
    clean(native.entra_scope.clone()).unwrap_or_else(|| SCOPE_AI_AZURE_DEFAULT.to_owned())
}

fn resource_from_scope(scope: &str) -> String {
    let trimmed = scope.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/.default")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_owned()
}

fn form_body(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", uri_encode(key, true), uri_encode(value, true)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_expiration(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        })
        .or_else(|| value.as_str().and_then(parse_rfc3339))
        .or_else(|| {
            let text = value.as_str()?.trim();
            for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
                if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(text, format) {
                    return Some(parsed.and_utc().timestamp());
                }
            }
            None
        })
}

fn parse_token_response(
    body: &[u8],
    label: &str,
    now: i64,
) -> Result<(String, Option<i64>), String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| format!("{label} returned invalid token JSON"))?;
    let token = value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| format!("{label} returned no access_token"))?
        .to_owned();
    let expires_at = value
        .get("expires_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
        })
        .map(|seconds| now + seconds)
        .or_else(|| value.get("expires_on").and_then(parse_expiration));
    Ok((token, expires_at))
}

fn token_endpoint(env: &dyn EnvSource, tenant: &str) -> String {
    let authority = clean(env.get("AZURE_AUTHORITY_HOST"))
        .unwrap_or_else(|| "https://login.microsoftonline.com".to_owned());
    format!(
        "{}/{tenant}/oauth2/v2.0/token",
        authority.trim_end_matches('/')
    )
}

fn client_secret_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    now: i64,
) -> Option<Result<String, String>> {
    let tenant = clean(env.get("AZURE_TENANT_ID"))?;
    let client_id = clean(env.get("AZURE_CLIENT_ID"))?;
    let secret = clean(env.get("AZURE_CLIENT_SECRET"))?;
    let scope = scope(native);
    let endpoint = token_endpoint(env, &tenant);
    let cache_key = format!(
        "secret:{}:{}:{}:{}:{}",
        endpoint,
        client_id,
        sha256_hex(secret.as_bytes()),
        scope,
        tenant
    );
    Some(cached_token(cache_key, now, || {
        let body = form_body(&[
            ("grant_type", "client_credentials".to_owned()),
            ("client_id", client_id.clone()),
            ("client_secret", secret.clone()),
            ("scope", scope.clone()),
        ]);
        let headers = vec![(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        )];
        let response = http.request(
            "POST",
            &endpoint,
            &headers,
            Some(body.as_bytes()),
            AZURE_TOKEN_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "Azure client-secret token request failed with HTTP {}",
                response.status
            ));
        }
        parse_token_response(&response.body, "Azure client-secret token request", now)
    }))
}

fn workload_identity_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    now: i64,
) -> Option<Result<String, String>> {
    let tenant = clean(env.get("AZURE_TENANT_ID"))?;
    let client_id = clean(env.get("AZURE_CLIENT_ID"))?;
    let token_file =
        clean(env.get("AZURE_FEDERATED_TOKEN_FILE")).map(|path| expand_home_with(env, &path))?;
    let scope = scope(native);
    let endpoint = token_endpoint(env, &tenant);
    let assertion = match read_bounded_file(&token_file) {
        Some(text) => text.trim().to_owned(),
        None => return Some(Err("Azure federated token file is unreadable".to_owned())),
    };
    if assertion.is_empty() {
        return Some(Err("Azure federated token file is empty".to_owned()));
    }
    let cache_key = format!(
        "workload:{}:{}:{}:{}",
        endpoint,
        client_id,
        scope,
        sha256_hex(assertion.as_bytes())
    );
    Some(cached_token(cache_key, now, || {
        let body = form_body(&[
            ("grant_type", "client_credentials".to_owned()),
            ("client_id", client_id.clone()),
            ("scope", scope.clone()),
            (
                "client_assertion_type",
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".to_owned(),
            ),
            ("client_assertion", assertion.clone()),
        ]);
        let headers = vec![(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        )];
        let response = http.request(
            "POST",
            &endpoint,
            &headers,
            Some(body.as_bytes()),
            AZURE_TOKEN_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "Azure workload-identity token request failed with HTTP {}",
                response.status
            ));
        }
        parse_token_response(&response.body, "Azure workload-identity token request", now)
    }))
}

fn managed_identity_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    now: i64,
) -> Option<Result<String, String>> {
    let scope = scope(native);
    let resource = resource_from_scope(&scope);
    let client_id = clean(env.get("AZURE_CLIENT_ID"));
    if let Some(endpoint) = clean(env.get("IDENTITY_ENDPOINT")) {
        let header = clean(env.get("IDENTITY_HEADER"));
        return Some(managed_identity_request(
            env,
            http,
            now,
            "app-service",
            &endpoint,
            "2019-08-01",
            &resource,
            client_id.as_deref(),
            header.as_deref().map(|value| ("X-IDENTITY-HEADER", value)),
            Duration::from_secs(5),
        ));
    }
    if let Some(endpoint) = clean(env.get("MSI_ENDPOINT")) {
        let secret = clean(env.get("MSI_SECRET"));
        return Some(managed_identity_request(
            env,
            http,
            now,
            "msi",
            &endpoint,
            "2017-09-01",
            &resource,
            client_id.as_deref(),
            secret.as_deref().map(|value| ("secret", value)),
            Duration::from_secs(5),
        ));
    }
    let (endpoint, explicit) = match clean(env.get("AZURE_IMDS_ENDPOINT")) {
        Some(endpoint) => (endpoint, true),
        None => ("http://169.254.169.254".to_owned(), false),
    };
    let timeout = if explicit {
        AZURE_IMDS_TIMEOUT
    } else {
        Duration::from_secs(1)
    };
    Some(managed_identity_request(
        env,
        http,
        now,
        "imds",
        &endpoint,
        "2018-02-01",
        &resource,
        client_id.as_deref(),
        Some(("Metadata", "true")),
        timeout,
    ))
}

#[allow(clippy::too_many_arguments)]
fn managed_identity_request(
    _env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    now: i64,
    source: &str,
    endpoint: &str,
    api_version: &str,
    resource: &str,
    client_id: Option<&str>,
    header: Option<(&str, &str)>,
    timeout: Duration,
) -> Result<String, String> {
    let base = endpoint.trim_end_matches('/');
    let path = if source == "imds" {
        format!("{base}/metadata/identity/oauth2/token")
    } else {
        base.to_owned()
    };
    let mut url = format!(
        "{path}?api-version={}&resource={}",
        uri_encode(api_version, true),
        uri_encode(resource, true)
    );
    if let Some(client_id) = client_id {
        url.push_str(&format!("&client_id={}", uri_encode(client_id, true)));
    }
    let cache_key = format!(
        "managed:{source}:{url}:{}",
        header
            .map(|(_, value)| sha256_hex(value.as_bytes()))
            .unwrap_or_default()
    );
    cached_token(cache_key, now, || {
        let headers = header
            .map(|(name, value)| vec![(name.to_owned(), value.to_owned())])
            .unwrap_or_default();
        let response = http.request("GET", &url, &headers, None, timeout)?;
        if response.status != 200 {
            return Err(format!(
                "Azure managed-identity token request failed with HTTP {}",
                response.status
            ));
        }
        parse_token_response(&response.body, "Azure managed-identity token request", now)
    })
}

fn run_azure_cli(
    env: &dyn EnvSource,
    resource: &str,
    tenant: Option<&str>,
) -> Result<String, String> {
    let binary = clean(env.get("AZURE_CLI_PATH")).unwrap_or_else(|| "az".to_owned());
    let mut command = Command::new(&binary);
    command.args([
        "account",
        "get-access-token",
        "--output",
        "json",
        "--resource",
        resource,
    ]);
    if let Some(tenant) = tenant {
        command.args(["--tenant", tenant]);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Azure CLI credential could not be started".to_owned())?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe
                    .take((MAX_CREDENTIAL_BODY + 1) as u64)
                    .read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = read(stdout.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let stderr = read(stderr.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let deadline = Instant::now() + Duration::from_secs(AZURE_CLI_TIMEOUT_SECONDS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = stdout.join().unwrap_or_default();
                let _err = stderr.join().unwrap_or_default();
                if !status.success() {
                    let code = status
                        .code()
                        .map_or_else(|| "signal".to_owned(), |code| code.to_string());
                    return Err(format!("Azure CLI credential exited {code}"));
                }
                if out.len() > MAX_CREDENTIAL_BODY {
                    return Err("Azure CLI credential produced too much output".to_owned());
                }
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err("Azure CLI credential timed out".to_owned());
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err("Azure CLI credential could not be waited on".to_owned());
            }
        }
    }
}

fn azure_cli_token(
    env: &dyn EnvSource,
    native: &NativeConfig,
    now: i64,
) -> Option<Result<String, String>> {
    let scope = scope(native);
    let resource = resource_from_scope(&scope);
    let binary = clean(env.get("AZURE_CLI_PATH")).unwrap_or_else(|| "az".to_owned());
    let tenant = clean(env.get("AZURE_TENANT_ID"));
    let cache_key = format!(
        "cli:{}:{}:{}",
        binary,
        resource,
        tenant.as_deref().unwrap_or("")
    );
    Some(cached_token(cache_key, now, || {
        let output = run_azure_cli(env, &resource, tenant.as_deref())?;
        let value: Value = serde_json::from_str(output.trim())
            .map_err(|_| "Azure CLI credential returned invalid JSON".to_owned())?;
        let token = value
            .get("accessToken")
            .or_else(|| value.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| "Azure CLI credential returned no accessToken".to_owned())?
            .to_owned();
        let expires_at = value
            .get("expires_on")
            .or_else(|| value.get("expiresOn"))
            .and_then(parse_expiration)
            .or_else(|| {
                value.get("expires_on").and_then(|value| {
                    value
                        .as_str()
                        .and_then(|text| text.parse::<i64>().ok())
                        .map(|seconds| now + seconds)
                })
            });
        Ok((token, expires_at))
    }))
}

fn resolve_azure_bearer_token_with(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    explicit: Option<&str>,
    now: i64,
) -> Result<String, String> {
    if let Some(token) = clean(explicit.map(str::to_owned))
        .or_else(|| clean(native.api_key.clone()))
        .or_else(|| {
            native
                .key_env
                .as_deref()
                .and_then(|name| env.get(name))
                .and_then(|value| clean(Some(value)))
        })
        .or_else(|| env.get("AZURE_FOUNDRY_ACCESS_TOKEN"))
        .or_else(|| env.get("AZURE_ACCESS_TOKEN"))
    {
        return Ok(token);
    }

    let mut errors = Vec::new();
    if let Some(result) = client_secret_token(env, http, native, now) {
        match result {
            Ok(token) => return Ok(token),
            Err(error) => errors.push(error),
        }
    }
    if let Some(result) = workload_identity_token(env, http, native, now) {
        match result {
            Ok(token) => return Ok(token),
            Err(error) => errors.push(error),
        }
    }
    if let Some(result) = managed_identity_token(env, http, native, now) {
        match result {
            Ok(token) => return Ok(token),
            Err(error) => errors.push(error),
        }
    }
    if let Some(result) = azure_cli_token(env, native, now) {
        match result {
            Ok(token) => return Ok(token),
            Err(error) => errors.push(error),
        }
    }
    Err(
        "No Azure Entra ID credential available. Set AZURE_TENANT_ID/AZURE_CLIENT_ID/AZURE_CLIENT_SECRET (or AZURE_FEDERATED_TOKEN_FILE), enable managed identity, run `az login`, or provide AZURE_FOUNDRY_ACCESS_TOKEN / model.api_key."
            .to_owned(),
    )
}

/// Resolve an Azure Entra bearer token. An explicit route/env token wins; otherwise the chain
/// tries client-secret environment credentials, workload identity, managed identity, and Azure CLI.
/// Response bodies, secrets, and CLI output are never included in errors.
pub fn resolve_azure_bearer_token(
    native: &NativeConfig,
    explicit: Option<&str>,
) -> Result<String, String> {
    resolve_azure_bearer_token_with(&ProcessEnv, &RealHttp, native, explicit, now_unix())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_support::{MapEnv, ScriptedHttp, ok_json, status};
    use serde_json::json;

    fn native(auth_mode: &str) -> NativeConfig {
        NativeConfig {
            auth_mode: Some(auth_mode.to_owned()),
            ..NativeConfig::default()
        }
    }

    #[test]
    fn explicit_token_wins_over_chain() {
        let env = MapEnv::new(&[
            ("AZURE_FOUNDRY_ACCESS_TOKEN", "explicit-jwt"),
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_CLIENT_SECRET", "secret"),
        ]);
        let http = ScriptedHttp::new(Vec::new());
        let token =
            resolve_azure_bearer_token_with(&env, &http, &native("entra_id"), None, 100).unwrap();
        assert_eq!(token, "explicit-jwt");
        assert!(http.requests().is_empty());
    }

    #[test]
    fn client_secret_chain_posts_scope_and_caches_token() {
        let env = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant-1"),
            ("AZURE_CLIENT_ID", "client-1"),
            ("AZURE_CLIENT_SECRET", "client-secret-value"),
            ("AZURE_AUTHORITY_HOST", "http://127.0.0.1:9/authority/"),
        ]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "entra-jwt", "expires_in": 3600})),
            Err("should be cached".to_owned()),
        ]);
        let native = native("entra_id");
        let token = resolve_azure_bearer_token_with(&env, &http, &native, None, 200).unwrap();
        assert_eq!(token, "entra-jwt");
        let requests = http.requests();
        assert_eq!(requests[0].0, "POST");
        assert_eq!(
            requests[0].1,
            "http://127.0.0.1:9/authority/tenant-1/oauth2/v2.0/token"
        );
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("grant_type=client_credentials"));
        assert!(body.contains("client_id=client-1"));
        assert!(body.contains("scope=https%3A%2F%2Fai.azure.com%2F.default"));
        let again = resolve_azure_bearer_token_with(&env, &http, &native, None, 201).unwrap();
        assert_eq!(again, "entra-jwt");
    }

    #[test]
    fn workload_identity_uses_federated_token_file_and_caches() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("federated.jwt");
        std::fs::write(&token_file, "federated-assertion").unwrap();
        let env = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_FEDERATED_TOKEN_FILE", token_file.to_str().unwrap()),
            ("AZURE_AUTHORITY_HOST", "http://127.0.0.1:10"),
        ]);
        let http = ScriptedHttp::new(vec![ok_json(json!({
            "access_token": "workload-jwt",
            "expires_on": 4102444800_i64
        }))]);
        let token =
            resolve_azure_bearer_token_with(&env, &http, &native("entra_id"), None, 300).unwrap();
        assert_eq!(token, "workload-jwt");
        let body = String::from_utf8(http.requests()[0].3.clone().unwrap()).unwrap();
        assert!(body.contains(
            "client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer"
        ));
        assert!(body.contains("client_assertion=federated-assertion"));
    }

    #[test]
    fn managed_identity_uses_identity_endpoint_header_and_resource() {
        let env = MapEnv::new(&[
            ("IDENTITY_ENDPOINT", "http://127.0.0.1:11/msi/token"),
            ("IDENTITY_HEADER", "identity-secret"),
            ("AZURE_CLIENT_ID", "user-assigned-client"),
        ]);
        let http = ScriptedHttp::new(vec![ok_json(json!({
            "access_token": "managed-jwt",
            "expires_on": "4102444800"
        }))]);
        let native = NativeConfig {
            auth_mode: Some("entra_id".to_owned()),
            entra_scope: Some("https://custom.example/.default".to_owned()),
            ..NativeConfig::default()
        };
        let token = resolve_azure_bearer_token_with(&env, &http, &native, None, 400).unwrap();
        assert_eq!(token, "managed-jwt");
        let request = &http.requests()[0];
        assert_eq!(
            request.1,
            "http://127.0.0.1:11/msi/token?api-version=2019-08-01&resource=https%3A%2F%2Fcustom.example&client_id=user-assigned-client"
        );
        assert!(
            request
                .2
                .iter()
                .any(|(key, value)| key == "X-IDENTITY-HEADER" && value == "identity-secret")
        );
    }

    #[cfg(unix)]
    #[test]
    fn azure_cli_token_is_parsed_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("az");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"accessToken\":\"cli-jwt\",\"expires_on\":\"4102444800\"}'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let env = MapEnv::new(&[
            ("AZURE_CLI_PATH", script.to_str().unwrap()),
            ("AZURE_TENANT_ID", "tenant"),
        ]);
        let http = ScriptedHttp::new(Vec::new());
        let native = native("entra_id");
        let token = resolve_azure_bearer_token_with(&env, &http, &native, None, 500).unwrap();
        assert_eq!(token, "cli-jwt");
        let again = resolve_azure_bearer_token_with(&env, &http, &native, None, 501).unwrap();
        assert_eq!(again, "cli-jwt");
    }

    #[test]
    fn near_expiry_refreshes_and_failures_redact_body() {
        let env = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_CLIENT_SECRET", "secret-value"),
            ("AZURE_AUTHORITY_HOST", "http://127.0.0.1:12"),
        ]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "short-1", "expires_in": 1})),
            ok_json(json!({"access_token": "short-2", "expires_in": 1})),
        ]);
        let native = native("entra_id");
        assert_eq!(
            resolve_azure_bearer_token_with(&env, &http, &native, None, 600).unwrap(),
            "short-1"
        );
        assert_eq!(
            resolve_azure_bearer_token_with(&env, &http, &native, None, 601).unwrap(),
            "short-2"
        );

        let http = ScriptedHttp::new(vec![status(500)]);
        let error = resolve_azure_bearer_token_with(&env, &http, &native, None, 602).unwrap_err();
        assert!(!error.contains("super-secret-should-not-leak"));
        assert!(!error.contains("secret-value"));
        assert!(error.contains("No Azure Entra ID credential"));
    }
}
