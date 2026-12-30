use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use hermes_config::model::NativeConfig;
use ring::digest;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};

use super::*;

mod cert;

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

fn decode_pem_block(text: &str, label: &str) -> Result<Vec<u8>, String> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = text
        .find(&begin)
        .ok_or_else(|| format!("Azure client certificate PEM has no {label} block"))?
        + begin.len();
    let stop = text[start..]
        .find(&end)
        .map(|offset| start + offset)
        .ok_or_else(|| format!("Azure client certificate PEM has no {label} block"))?;
    let body: String = text[start..stop]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| format!("Azure client certificate PEM has an invalid {label} block"))
}

fn client_certificate_assertion(
    cert_path: &Path,
    client_id: &str,
    token_endpoint: &str,
    now: i64,
    password: Option<&str>,
) -> Result<String, String> {
    let pem = read_bounded_file(cert_path).ok_or_else(|| {
        "Azure client certificate file is missing, empty or unreadable (PFX/PKCS#12 files are not supported; provide a PEM certificate and key)"
            .to_owned()
    })?;
    let certificate = decode_pem_block(&pem, "CERTIFICATE")?;
    let (der, pkcs1) = if pem.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") {
        let password = password.ok_or_else(|| {
            "Azure client certificate is encrypted but AZURE_CLIENT_CERTIFICATE_PASSWORD is not set"
                .to_owned()
        })?;
        let encrypted = decode_pem_block(&pem, "ENCRYPTED PRIVATE KEY")?;
        let decrypted = cert::decrypt_pkcs8_pbes2(&encrypted, password).map_err(|error| {
            format!("Azure client certificate private key could not be decrypted: {error}")
        })?;
        (decrypted, false)
    } else {
        if password.is_some() {
            return Err(
                "Azure client certificate password was provided but the private key is not a password-protected PKCS#8 PEM block"
                    .to_owned(),
            );
        }
        match decode_pem_block(&pem, "PRIVATE KEY") {
            Ok(der) => (der, false),
            Err(_) => (decode_pem_block(&pem, "RSA PRIVATE KEY")?, true),
        }
    };
    let thumbprint = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, &certificate);
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = json!({
        "alg": "RS256",
        "typ": "JWT",
        "x5t": engine.encode(thumbprint.as_ref()),
    });
    let claims = json!({
        "aud": token_endpoint,
        "iss": client_id,
        "sub": client_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "nbf": now - 60,
        "iat": now,
        "exp": now + 600,
    });
    let signing_input = format!(
        "{}.{}",
        engine.encode(header.to_string()),
        engine.encode(claims.to_string())
    );
    let key_pair = if pkcs1 {
        RsaKeyPair::from_der(&der)
    } else {
        RsaKeyPair::from_pkcs8(&der)
    }
    .map_err(|_| "Azure client certificate private key is invalid".to_owned())?;
    let rng = SystemRandom::new();
    let mut signature = vec![0_u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .map_err(|_| "Azure client certificate JWT signing failed".to_owned())?;
    Ok(format!("{signing_input}.{}", engine.encode(signature)))
}

fn client_certificate_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    now: i64,
) -> Option<Result<String, String>> {
    let tenant = clean(env.get("AZURE_TENANT_ID"))?;
    let client_id = clean(env.get("AZURE_CLIENT_ID"))?;
    let cert_path = clean(env.get("AZURE_CLIENT_CERTIFICATE_PATH"))?;
    let password = clean(env.get("AZURE_CLIENT_CERTIFICATE_PASSWORD"));
    let path = expand_home_with(env, &cert_path);
    let scope = scope(native);
    let endpoint = token_endpoint(env, &tenant);
    let cert_bytes = match std::fs::read(&path) {
        Ok(bytes) if bytes.len() <= MAX_CREDENTIAL_BODY => bytes,
        Ok(_) => return Some(Err("Azure client certificate file is too large".to_owned())),
        Err(_) => {
            return Some(Err(
                "Azure client certificate file is missing, empty or unreadable".to_owned(),
            ));
        }
    };
    let cache_key = format!(
        "cert:{}:{}:{}:{}:{}:{}",
        endpoint,
        client_id,
        sha256_hex(&cert_bytes),
        sha256_hex(password.as_deref().unwrap_or("").as_bytes()),
        scope,
        tenant
    );
    Some(cached_token(cache_key, now, || {
        let assertion =
            client_certificate_assertion(&path, &client_id, &endpoint, now, password.as_deref())?;
        let body = form_body(&[
            ("grant_type", "client_credentials".to_owned()),
            ("client_id", client_id.clone()),
            ("scope", scope.clone()),
            (
                "client_assertion_type",
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".to_owned(),
            ),
            ("client_assertion", assertion),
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
                "Azure client-certificate token request failed with HTTP {}",
                response.status
            ));
        }
        parse_token_response(
            &response.body,
            "Azure client-certificate token request",
            now,
        )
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

fn run_azure_command(binary: &str, args: &[String], label: &str) -> Result<String, String> {
    let mut command = Command::new(binary);
    command.args(args);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| format!("{label} credential could not be started"))?;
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
                    return Err(format!("{label} credential exited {code}"));
                }
                if out.len() > MAX_CREDENTIAL_BODY {
                    return Err(format!("{label} credential produced too much output"));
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
                return Err(format!("{label} credential timed out"));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err(format!("{label} credential could not be waited on"));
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

fn run_azure_cli(
    env: &dyn EnvSource,
    resource: &str,
    tenant: Option<&str>,
) -> Result<String, String> {
    let binary = clean(env.get("AZURE_CLI_PATH")).unwrap_or_else(|| "az".to_owned());
    let mut args = vec![
        "account".to_owned(),
        "get-access-token".to_owned(),
        "--output".to_owned(),
        "json".to_owned(),
        "--resource".to_owned(),
        resource.to_owned(),
    ];
    if let Some(tenant) = tenant {
        args.push("--tenant".to_owned());
        args.push(tenant.to_owned());
    }
    run_azure_command(&binary, &args, "Azure CLI")
}

/// Bounded Azure Developer CLI (`azd auth token`) source. `AZD_CLI_PATH` overrides the binary
/// for tests/installations outside PATH.
fn azd_cli_token(
    env: &dyn EnvSource,
    native: &NativeConfig,
    now: i64,
) -> Option<Result<String, String>> {
    let scope = scope(native);
    let binary = clean(env.get("AZD_CLI_PATH")).unwrap_or_else(|| "azd".to_owned());
    let tenant = clean(env.get("AZURE_TENANT_ID"));
    let cache_key = format!(
        "azd:{}:{}:{}",
        binary,
        scope,
        tenant.as_deref().unwrap_or("")
    );
    Some(cached_token(cache_key, now, || {
        let mut args = vec![
            "auth".to_owned(),
            "token".to_owned(),
            "--output".to_owned(),
            "json".to_owned(),
            "--scope".to_owned(),
            scope.clone(),
        ];
        if let Some(tenant) = tenant.as_deref() {
            args.push("--tenant-id".to_owned());
            args.push(tenant.to_owned());
        }
        let output = run_azure_command(&binary, &args, "Azure Developer CLI")?;
        let value: Value = serde_json::from_str(output.trim())
            .map_err(|_| "Azure Developer CLI credential returned invalid JSON".to_owned())?;
        let token = value
            .get("token")
            .or_else(|| value.get("accessToken"))
            .or_else(|| value.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| "Azure Developer CLI credential returned no token".to_owned())?
            .to_owned();
        let expires_at = value
            .get("expiresOn")
            .or_else(|| value.get("expires_on"))
            .and_then(parse_expiration);
        Ok((token, expires_at))
    }))
}

/// Bounded PowerShell (`Get-AzAccessToken`) source. Upstream's `DefaultAzureCredential` includes
/// `PowerShellCredential` on Windows; tests/installations can point `AZURE_POWERSHELL_PATH` at a
/// fake executable on any platform.
fn powershell_token(
    env: &dyn EnvSource,
    native: &NativeConfig,
    now: i64,
) -> Option<Result<String, String>> {
    let explicit = clean(env.get("AZURE_POWERSHELL_PATH"));
    if explicit.is_none() && !cfg!(windows) {
        return None;
    }
    let binary = explicit.unwrap_or_else(|| "powershell".to_owned());
    let scope = scope(native);
    let resource = resource_from_scope(&scope);
    let cache_key = format!(
        "powershell:{}:{}:{}",
        binary,
        resource,
        clean(env.get("AZURE_TENANT_ID")).as_deref().unwrap_or("")
    );
    Some(cached_token(cache_key, now, || {
        let escaped = resource.replace('\'', "''");
        let script = format!(
            "$ErrorActionPreference='Stop'; $t = Get-AzAccessToken -ResourceUrl '{escaped}' -WarningAction SilentlyContinue; if ($null -eq $t) {{ exit 1 }}; [pscustomobject]@{{Token=[string]$t.Token; ExpiresOn=$t.ExpiresOn}} | ConvertTo-Json -Compress"
        );
        let args = vec![
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            script,
        ];
        let output = run_azure_command(&binary, &args, "Azure PowerShell")?;
        let output = output.trim().trim_start_matches('\u{feff}');
        let value: Value = serde_json::from_str(output)
            .map_err(|_| "Azure PowerShell credential returned invalid JSON".to_owned())?;
        if let Some(token) = value
            .as_str()
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            return Ok((token.to_owned(), None));
        }
        let token = value
            .get("Token")
            .or_else(|| value.get("token"))
            .or_else(|| value.get("accessToken"))
            .or_else(|| value.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| "Azure PowerShell credential returned no token".to_owned())?
            .to_owned();
        let expires_at = value
            .get("ExpiresOn")
            .or_else(|| value.get("expiresOn"))
            .or_else(|| value.get("expires_on"))
            .and_then(parse_expiration);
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
    if let Some(result) = client_certificate_token(env, http, native, now) {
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
    if let Some(result) = azd_cli_token(env, native, now) {
        match result {
            Ok(token) => return Ok(token),
            Err(error) => errors.push(error),
        }
    }
    if let Some(result) = powershell_token(env, native, now) {
        match result {
            Ok(token) => return Ok(token),
            Err(error) => errors.push(error),
        }
    }
    Err(
        "No Azure Entra ID credential available. Set AZURE_TENANT_ID/AZURE_CLIENT_ID/AZURE_CLIENT_SECRET, AZURE_CLIENT_CERTIFICATE_PATH, or AZURE_FEDERATED_TOKEN_FILE, enable managed identity, run `az login`/`azd auth login`, or provide AZURE_FOUNDRY_ACCESS_TOKEN / model.api_key."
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

    const TEST_CERT_PRIVATE_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIEuwIBADANBgkqhkiG9w0BAQEFAASCBKUwggShAgEAAoIBAQDnbhU/fY6YEv7A\n8723iUJhONygQh6rk3RJ7z5354MJtdgr9hUKYnOYaAcHw6wNuXV1YMMQLELjpWRV\nHZPCS7c03pGiB8joye+mn7ZYHNOfectXO7u6zLzr4RruXESrGGY7UOKO+0g1hWL2\nMqCDvlTXeocgMsKZrgdv8IxY42KefxgGVzEvtaKAAortWc9TQfqGJMUr6AltVLKL\nKuGrKUYOi9HQNYeaTmNhzfb4KUdo2VAncfGyb9ktjSbf2HCyki0tgeS44yHchBDO\nKlHF7X/17iLjyOaKuQz9i0AUSn7MeaO5LJPlyhAUjHllL/Cw0RozZZonKnUNhzBq\npxphQidBAgMBAAECgf86pcr8q/TW1Pl6LEqHmGEaAi7m7dqX4GY31kkeWaz7aPm/\nKj1qxEhG9xXRAeU4FSeO91Z3YsAQsHkcmMI5GrbyzvRY+2AOnh39O7wZ2DRI1bSS\nBrEsRXYa0JDilr9QHH7LyVOgqE1EQukxOuMyf6lAceyMXFC0YUXBOFRYskbrow4e\n7O+1CsPTJCJfXlhS8ESD6eZ7KXDZ5p9ySkF83bbfh9JC/stLrhecaqdpPr1NwNNm\nBCG682bchziSydxFQlZeazD1CdfYVhdKVrazGjsYx87jfJC09QO/B0zg9Ao25/VD\nWjrBmCv5UAyNO+sfwO7aTdj7nxnEkMeWWw4zdwkCgYEA/NUTEAxa+ryvj0InWG9k\nXglcfu4HMhCEfJdoQG5PHT6BB8iC9MwQ+VreUBvS/rO+C3ZLz7Bh7tK6yXw2YIbd\nhIj2WYGcWfcL3VG65k/p0+417+m7hIn/ebcOuP+zIEOplpzsK7A0U9jKi0DvbWhv\nClBu92tsLPrfUVilTPmTnVkCgYEA6lRdD1mykJy6PDs3hmhrTrwwrzouGOoEGu6t\nm7O9Pw053hY7enmAckAec7+iJQAcPLHF1BZyBL68VhUq9M7+tu9++bOoPzsU0NQE\n3EPvOsgLcPP05ul0I32PlMOu35lNpNvjtDwy3/i8af2lv4bXO13VyJFx/Yjf6k4k\nwNmLFCkCgYAPQAbrU+N09kacnH/lDKsAJQ5oNZFHismC/lryb/Tjra54urZzb4+i\nisGYEWWTqWHQLS17dIcjsaBEoPJith/Ma7p4QaIdpxIXImPkmnNfLiIgu3dtEinP\nvKPtsraqPoqPJB32sKUnXY8yAROwBLmV5K4czGT0/ZjUvkUSNIeb2QKBgQCJSFGY\n26kElf15qgu2n9g2MYSoNAKrr/YlvS1SqfO2S85aMVY5Q5Of27a7g0rAOJdSa6gF\nv/yekQwPtqkK8XZCwH74VWu9V6SzT3NlhBtUqbwiOZqB6cWTwUzsD9SUxOC7M+Ps\nRNRdaQEha2u+kIXqDuhfb+6DZbwhLhTUMt8LOQKBgBVzJfHLvWARpmiMWSVx+52Z\n2kwtX2IjQNvyZADXvYEmgOsGaRwTvXhUB5LwmzpRYxxWghZudp/wS9qBg+jwJ2BG\nmKPjXqduwkr7ZhgdR0D6qPL3Ern1mHy/9syMyp9Iwl3OuqxjEUjfle+o5QQRczUs\nX6q1EvdjcteWF3Wx5yIN\n-----END PRIVATE KEY-----\n";

    const TEST_ENCRYPTED_CERT_PRIVATE_KEY: &str = "-----BEGIN ENCRYPTED PRIVATE KEY-----\nMIIFJTBfBgkqhkiG9w0BBQ0wUjAxBgkqhkiG9w0BBQwwJAQQIUQhIDEQnwL5qCH4\nYjkJYwICCAAwDAYIKoZIhvcNAgkFADAdBglghkgBZQMEASoEEEofBYRXJ0pREG6f\ntm2MnWcEggTAiqJINyElURGFtOGz3k4a92G7aPbQw51/iyPd6ho9mXzpibPYpNg5\nvX4sJ6XW+6erEQC/ysiY61To8gSGXLZmenlPbbmn47pw4VnNLZFa4uTmmNPjN7JG\net8WFJmEoGGa2YrW8Zoin9LcETty7dpLU6jdMp2YpGe7FBktJ9dxLpeZdy7zYXKz\nLEEul7jGFyfJE/EcR8Q6XEHPj3MmZZgi3YzqGaPPGCEAcjUGTQ180Y/yuH7XkelE\n50+DNSUr3kPYN+a7k6tr+LCWuOoiDrCvc1RHCb1LQDZrZc7qOqEkVUWhxt6b5Til\nSyweECLwDJjNvMkexTASXFRL0DAbpjpySefrPxjF/U6Co7v9jR/t0uugMwi7FbiM\nm71fjrJ+aH7yl5FoGorFrLyLlRwYAn4llsfTGnY68WGiXKoMZAQOADJxoksMhOWL\nr8iOtAeTPNgcBad4/ARZInasMGBkXtnzn3+OyBlg58lA0S2g6UpPwQ+fmloBtJT5\n4mMGWYoPviNRtN+YJ3wz6gc2JcWGhHA1i/XxAihhx5e3/jszYP1QPeivB1XTVA2j\nTwBbgS9dmTBSt62cxWsOezNm7MF3CVOr4AUebYuMsPv6yXiRKk1LeMmAIpH3fkuy\nVCtljTvRqxY6K2p3K5zdhPgbZKT0BAwqPFSGZw4/+RdT5p3bWhnYV4T1JysRQuyi\nt80V1G9Fcd5T8uxDgK+57fjKj8/9CpWUO7cQIULFOHH8HPCyubj/7xftQrXnn9Rq\n9VhJ2jk/aY05JWESWNwgLAxOA/rQt8YMOfbPhITTFgHpDwygHfjMItnGmL9g64P/\nX6NgSVzyK7hz3Ox3uHV4fdkW0cadAVVWVo+vVGVi+SdwtnTzpvMI9do2g0ZHZt8F\nT8jhDFe/cdwAHr/n6sgYtoBomXmI9SIDuAFCJSCuqiSc26tbyDE6bu+65FkRTEqj\nAh0fJCUYmp+RZpDH3fuvBondWqgNVmlpxtr/1SaRUxoRgz7F4upT0qBeeYUfqkL/\n5/4kw6crl3U3K2L7oK1gdQGD+oZArBX6eDMd0gJ0poLE+uL2R1QszWTaxVGS38l1\nn4BVl+VnvWOAWGK35E0r0OcqJmpDr25qwIHmF+ixOlez1xn9X3f+CGWHpNhgxV1H\n7vcgmKqCFBWUfIk3qwPLGfoUhyRdXgsNT/1uJaGnEdP4SH4cew5K3al3MIW2Ohtl\nh0QJHhzogucx38DN+uUcaxvRwU714c/Lt6+xgqZX12m+3rNZcpdmXvlUt2+XYzFZ\ntAwdsuECfuuhEGh0b899LwH//QSWEiD4cjRLrEVZDUk9CB5KGe8fr/11Cga4JfA1\n53WJC3/CMG18SlW1vBDW8O8buN6ei19krJdpw/0dyFDtD9jiohcU9caicMcmyqs/\ntMLusPKBXUSMBH1sdvtyABtqbLjHh3z/7FN8nRSmkCPFeAeH75hsBEs7YsL0koIg\nfxHGMWRp0Yh3En9H0QlkKrBNHjbg87xExREbUXVYD52sH/cEef3lbtydifVBnZOC\nLvI2xk/XsPzWJ3K4FJpW6cHe+303wc7mOhPcMrb8hY9XoNfa1nM4EkRB+MshtQEc\nyyuCpTwKgwMLBKGlUlbsTGEk9FiehKbDPA==\n-----END ENCRYPTED PRIVATE KEY-----\n";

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
    fn client_certificate_chain_mints_jwt_assertion_and_caches() {
        let dir = tempfile::tempdir().unwrap();
        let cert_file = dir.path().join("cert.pem");
        let cert_der = b"test-certificate-der";
        let cert_b64 = base64::engine::general_purpose::STANDARD.encode(cert_der);
        std::fs::write(
            &cert_file,
            format!(
                "-----BEGIN CERTIFICATE-----\n{cert_b64}\n-----END CERTIFICATE-----\n{}",
                TEST_CERT_PRIVATE_KEY
            ),
        )
        .unwrap();
        let env = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_CLIENT_CERTIFICATE_PATH", cert_file.to_str().unwrap()),
            ("AZURE_AUTHORITY_HOST", "http://127.0.0.1:13"),
        ]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "cert-jwt", "expires_in": 3600})),
            Err("should be cached".to_owned()),
        ]);
        let native = native("entra_id");
        let token = resolve_azure_bearer_token_with(&env, &http, &native, None, 700).unwrap();
        assert_eq!(token, "cert-jwt");
        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].1,
            "http://127.0.0.1:13/tenant/oauth2/v2.0/token"
        );
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("grant_type=client_credentials"));
        assert!(body.contains("client_id=client"));
        assert!(body.contains(
            "client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer"
        ));
        let assertion = body
            .split('&')
            .find_map(|pair| pair.strip_prefix("client_assertion="))
            .expect("client_assertion");
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header: Value =
            serde_json::from_slice(&engine.decode(assertion.split('.').next().unwrap()).unwrap())
                .unwrap();
        let claims: Value =
            serde_json::from_slice(&engine.decode(assertion.split('.').nth(1).unwrap()).unwrap())
                .unwrap();
        let thumbprint = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, cert_der);
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["x5t"], engine.encode(thumbprint.as_ref()));
        assert_eq!(
            claims["aud"],
            "http://127.0.0.1:13/tenant/oauth2/v2.0/token"
        );
        assert_eq!(claims["iss"], "client");
        assert_eq!(claims["sub"], "client");
        assert_eq!(claims["exp"].as_i64(), Some(1300));
        assert!(
            assertion
                .split('.')
                .nth(2)
                .is_some_and(|sig| !sig.is_empty())
        );
        let again = resolve_azure_bearer_token_with(&env, &http, &native, None, 701).unwrap();
        assert_eq!(again, "cert-jwt");
        assert_eq!(http.requests().len(), 1);

        // Missing file and password-protected keys fail closed without leaking paths/secrets.
        let missing = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            (
                "AZURE_CLIENT_CERTIFICATE_PATH",
                dir.path().join("missing.pem").to_str().unwrap(),
            ),
        ]);
        let error = resolve_azure_bearer_token_with(
            &missing,
            &ScriptedHttp::new(Vec::new()),
            &native,
            None,
            702,
        )
        .unwrap_err();
        assert!(!error.contains("missing.pem"));
        assert!(error.contains("No Azure Entra ID credential"));
        let locked = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_CLIENT_CERTIFICATE_PATH", cert_file.to_str().unwrap()),
            ("AZURE_CLIENT_CERTIFICATE_PASSWORD", "secret-password"),
        ]);
        let error = client_certificate_token(&locked, &ScriptedHttp::new(Vec::new()), &native, 703)
            .unwrap()
            .unwrap_err();
        assert!(error.contains("password-protected"));
        assert!(!error.contains("secret-password"));
    }

    #[cfg(unix)]
    #[test]
    fn azd_cli_token_is_parsed_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("azd");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"token\":\"azd-jwt\",\"expiresOn\":\"2099-01-01T00:00:00Z\"}'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let env = MapEnv::new(&[
            ("AZD_CLI_PATH", script.to_str().unwrap()),
            ("AZURE_TENANT_ID", "tenant"),
        ]);
        let http = ScriptedHttp::new(Vec::new());
        let native = native("entra_id");
        let token = resolve_azure_bearer_token_with(&env, &http, &native, None, 800).unwrap();
        assert_eq!(token, "azd-jwt");
        let again = resolve_azure_bearer_token_with(&env, &http, &native, None, 801).unwrap();
        assert_eq!(again, "azd-jwt");
    }

    #[cfg(unix)]
    #[test]
    fn powershell_token_is_parsed_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("pwsh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"Token\":\"powershell-jwt\",\"ExpiresOn\":\"2099-01-01T00:00:00Z\"}'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let env = MapEnv::new(&[
            ("AZURE_POWERSHELL_PATH", script.to_str().unwrap()),
            ("AZURE_TENANT_ID", "tenant"),
        ]);
        let http = ScriptedHttp::new(Vec::new());
        let native = native("entra_id");
        let token = resolve_azure_bearer_token_with(&env, &http, &native, None, 820).unwrap();
        assert_eq!(token, "powershell-jwt");
        let again = resolve_azure_bearer_token_with(&env, &http, &native, None, 821).unwrap();
        assert_eq!(again, "powershell-jwt");
    }

    #[test]
    fn encrypted_pkcs8_client_certificate_decrypts_and_mints_assertion() {
        let dir = tempfile::tempdir().unwrap();
        let cert_file = dir.path().join("encrypted-cert.pem");
        let cert_der = b"encrypted-test-cert-der";
        let cert_b64 = base64::engine::general_purpose::STANDARD.encode(cert_der);
        std::fs::write(
            &cert_file,
            format!(
                "-----BEGIN CERTIFICATE-----\n{cert_b64}\n-----END CERTIFICATE-----\n{}",
                TEST_ENCRYPTED_CERT_PRIVATE_KEY
            ),
        )
        .unwrap();
        let env = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_CLIENT_CERTIFICATE_PATH", cert_file.to_str().unwrap()),
            ("AZURE_CLIENT_CERTIFICATE_PASSWORD", "cert-password"),
            ("AZURE_AUTHORITY_HOST", "http://127.0.0.1:14"),
        ]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "encrypted-cert-jwt", "expires_in": 3600})),
            Err("should be cached".to_owned()),
        ]);
        let native = native("entra_id");
        let token = resolve_azure_bearer_token_with(&env, &http, &native, None, 900).unwrap();
        assert_eq!(token, "encrypted-cert-jwt");
        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        let assertion = body
            .split('&')
            .find_map(|pair| pair.strip_prefix("client_assertion="))
            .expect("client_assertion");
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header: Value =
            serde_json::from_slice(&engine.decode(assertion.split('.').next().unwrap()).unwrap())
                .unwrap();
        let thumbprint = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, cert_der);
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["x5t"], engine.encode(thumbprint.as_ref()));
        assert!(
            assertion
                .split('.')
                .nth(2)
                .is_some_and(|signature| !signature.is_empty())
        );

        let wrong = MapEnv::new(&[
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_CLIENT_CERTIFICATE_PATH", cert_file.to_str().unwrap()),
            ("AZURE_CLIENT_CERTIFICATE_PASSWORD", "wrong-password-secret"),
            ("AZURE_AUTHORITY_HOST", "http://127.0.0.1:14"),
        ]);
        let error = client_certificate_token(&wrong, &ScriptedHttp::new(Vec::new()), &native, 901)
            .unwrap()
            .unwrap_err();
        assert!(!error.contains("wrong-password-secret"), "{error}");
        assert!(error.contains("decrypted"), "{error}");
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
