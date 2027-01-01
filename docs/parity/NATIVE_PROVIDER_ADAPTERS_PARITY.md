# Native Provider Adapters Parity Notes

Upstream reference: pinned checkout `403e21026342e4fb5856fee10926213e10b9e678`.

This branch adds bounded, native wire adapters for AWS Bedrock, Google Gemini/Vertex, and
Microsoft Azure Foundry, plus provider-profile selection and config parsing for their native
settings. Existing OpenAI Chat Completions, Anthropic Messages, Codex Responses and
prompt-cache behavior is preserved.

## Implemented

### Shared config and routing

- `ModelConfig::native: NativeConfig` (`crates/config/src/model.rs`) parses:
  - `model.region`, else `bedrock.region` / `vertex.region`
  - `model.deployment` / `model.deployment_name`
  - `model.api_version` / `model.azure_api_version`
  - `model.auth_mode`
  - `model.credentials` / `model.credentials_path` / `model.credentials_file`
  - `model.profile` / `model.aws_profile`
  - `model.api_key`, `model.key_env` / `model.api_key_env`
  - `model.project_id`, else `vertex.project_id`
  - `bedrock.guardrail.{guardrail_identifier,guardrail_version,stream_processing_mode,trace}`
  - existing `model.default_headers` / `model.extra_headers` still merge as before
- New `ApiMode` variants: `bedrock_converse` and `gemini_native` (with configured aliases
  such as `bedrock`, `converse`, `gemini`, `generate_content`, `vertex_native`, `vertex`).
- `ApiMode::resolve_for` selects provider-declared modes before URL inference, keeps
  Gemini `/openai` bases on Chat Completions, and upgrades Azure Foundry `gpt-5*` / `codex` /
  `o1` / `o3` / `o4` deployments to `codex_responses` unless Anthropic Messages was selected.
- Built-in profiles added: `gemini`, `vertex`, `bedrock`, `azure-foundry`, with upstream
  aliases (`google`, `google-vertex`, `aws`, `azure`, ...).
- `custom::main_route` resolves those built-in profiles (endpoint from explicit/base URL/config/env,
  credential from env/config/profile) and all CLI, cron, RPC and gateway model builders apply
  `NativeConfig` through `ChatModel::with_native_options`. `background_review::MainRoute` carries
  the native settings too.
- Request traces record the final Bedrock/Gemini request bodies under their wire names.

### AWS Bedrock Converse / ConverseStream

- Direct Bedrock Runtime REST transport:
  - `POST /model/{urlencoded-model-id}/converse`
  - `POST /model/{urlencoded-model-id}/converse-stream`
- Auth (resolved per request with expiry-aware in-process caching and redacted errors):
  - `AWS_BEARER_TOKEN_BEDROCK` / route key -> `Authorization: Bearer`
  - SigV4 (`AWS4-HMAC-SHA256`) with `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` +
    optional `AWS_SESSION_TOKEN`
  - named profile credentials from `~/.aws/credentials` / `~/.aws/config` (or
    `model.credentials` / `AWS_SHARED_CREDENTIALS_FILE` / `AWS_CONFIG_FILE`) and region from
    config (or `model.profile` / `AWS_PROFILE` / `AWS_DEFAULT_PROFILE`), with standard
    `AWS_REGION` / `AWS_DEFAULT_REGION` precedence
  - profile `credential_process` (bounded timeout, Version 1 JSON, cached until `Expiration`)
  - profile `role_arn` + `source_profile` (or `credential_source` Environment/ECS/IMDS) STS
    `AssumeRole` via SigV4, with optional `role_session_name` / `external_id` and cached
    temporary credentials
  - ECS/container credentials from `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI` /
    `AWS_CONTAINER_CREDENTIALS_FULL_URI`, with `AWS_CONTAINER_AUTHORIZATION_TOKEN` or
    `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`
  - EC2 IMDSv2 (`PUT /latest/api/token` then role listing and credential JSON), honoring
    `AWS_EC2_METADATA_SERVICE_ENDPOINT` / `AWS_METADATA_SERVICE_ENDPOINT`, with a bounded
    IMDSv1 fallback on token endpoint 403/404/405 and `AWS_EC2_METADATA_DISABLED`
  - region also read from `bedrock-runtime.<region>.amazonaws.com`
- OpenAI-shaped runtime messages/tools translate to Converse:
  - `system` blocks, merged user/assistant alternation with leading/trailing user padding
  - `toolConfig.tools[].toolSpec` with `inputSchema.json`
  - `toolUse` and `toolResult` blocks
  - `inferenceConfig.maxTokens` (default 4096, boosted caps on recovery)
  - configured `guardrailConfig`
- Converse JSON responses parse text, `toolUse` calls, `reasoningContent`, stop reasons
  (`end_turn`, `stop_sequence`, `tool_use`, `max_tokens`, `content_filtered`,
  `guardrail_intervened`) and usage/cache counters into `ModelReply` / `TokenUsage`.
- ConverseStream decodes binary `application/vnd.amazon.eventstream` frames incrementally:
  prelude/message CRC32 verification, typed headers, `messageStart`, `contentBlockStart`,
  `contentBlockDelta`, `contentBlockStop`, `messageStop`, `metadata`, and exception/error events.
  A stream ending before `messageStop` fails rather than committing partial output.
- Streaming text pushes deltas to `TextOutput`; streamed tool calls become runtime
  `ModelReply::ToolCalls`; usage is reported once per completed stream.
- Non-streaming and streaming requests/errors are tested against loopback servers, including
  independent SigV4 signature recomputation.

### Google Gemini / Vertex generateContent

- Native REST transport:
  - `{normalized-base}/models/{bare-model}:generateContent`
  - `{normalized-base}/models/{bare-model}:streamGenerateContent?alt=sse`
- Base URL normalization mirrors upstream `gemini_urls`:
  - AI Studio default `/v1beta`
  - Vertex `aiplatform` / `projects/.../locations/...` paths completed with
    `/v1beta1/publishers/google` (or existing version)
  - `/openai` suffix stripped
- Auth:
  - `x-goog-api-key` for `gemini` (default) / `auth_mode: api_key` / express keys
  - `Authorization: Bearer` for `vertex` OAuth tokens (`VERTEX_ACCESS_TOKEN`,
    `GOOGLE_OAUTH_ACCESS_TOKEN`, `ya29...`/JWT-shaped route keys, or `auth_mode: bearer`)
  - credential files resolve `model.credentials` (when it exists), then
    `VERTEX_CREDENTIALS_PATH`, `GOOGLE_APPLICATION_CREDENTIALS`, and the well-known gcloud ADC
    file; a static `access_token` field is used directly
  - Google service-account JSON mints an RS256 JWT assertion and exchanges it at its
    `token_uri` (`grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer`) with expiry-aware
    caching and refresh before expiry; authorized-user ADC JSON refreshes via
    `refresh_token`
  - Vertex without a file falls back to the GCE metadata token endpoint
    (`GCE_METADATA_HOST` / `GCE_METADATA_IP` override for loopback tests) with
    `Metadata-Flavor: Google`
  - project id resolves `VERTEX_PROJECT_ID` > config `model.project_id` / `vertex.project_id`
    > `GOOGLE_CLOUD_PROJECT` > credential-file `project_id`
  - route keys use a `google-adc` sentinel so service-account/ADC tokens refresh per request
    instead of freezing a pre-minted token into the route
- Request translation:
  - `contents`, `systemInstruction`
  - Gemini-compatible `functionDeclarations` (`parametersJsonSchema` on `/v1beta`, sanitized
    `parameters` elsewhere; same-document `$ref` inlining; type-array -> scalar/nullable/anyOf;
    required pruning; numeric/boolean enum stringification)
  - `functionCall` / `functionResponse` parts (with Gemini 3 tool-call ids), structured JSON
    tool responses, schema-bearing tool results demoted to opaque text
  - strict user/model alternation merge with interrupted-response placeholder between
    function-response and human user turns
  - Gemini thought signature capture/replay (`google_tool_signature` /
    `google_thought_signature`, `skip_thought_signature_validator` fallback)
  - `generationConfig.maxOutputTokens` (65,535 default, thinking headroom) and
    `thinkingConfig` from `agent.reasoning_effort` / model family
- Response translation:
  - parts, thought parts, function calls, `finishReason` mapping, `promptFeedback.blockReason`
    refusal handling, `usageMetadata` (including thoughts and cached token normalization)
  - SSE parsing (including errors and usageMetadata on finish)
- Summary/compaction requests supported via `summary_body` and `Model::summarize` paths.

### Azure Foundry / Azure OpenAI

- `azure-foundry` provider and `*.azure.com` hosts are recognized by existing OpenAI-compatible
  transports (Chat Completions, Codex Responses) and Anthropic Messages:
  - API-key auth sends `api-key` (OpenAI-style) or `Authorization: Bearer` (Anthropic-style)
  - `auth_mode: entra_id` / `bearer` sends `Authorization: Bearer` only (never `api-key`)
  - configured `deployment` overrides the wire `model` and selects legacy
    `/openai/deployments/{deployment}/…` paths when the base is not `/v1`
  - `api-version` comes from `model.api_version`, else base URL `?api-version=...`, else
    Azure default (`2025-04-15` for Anthropic, `2025-04-01-preview` for legacy deployments)
  - `base_url` query strings are accepted only when they carry `api-version`
  - GPT-5.x / codex / o-series auto-upgrade to Responses API
- Credentials resolve from `model.api_key`, `model.key_env`, `AZURE_FOUNDRY_API_KEY`, and
  `AZURE_FOUNDRY_ACCESS_TOKEN` / `AZURE_ACCESS_TOKEN` for bearer mode.
- `auth_mode: entra_id` / `bearer` with no explicit token uses an injectable bounded Entra chain:
  scope from `model.entra.scope` / `model.entra_scope` (default `https://ai.azure.com/.default`),
  then client-secret environment service principal (`AZURE_TENANT_ID` / `AZURE_CLIENT_ID` /
  `AZURE_CLIENT_SECRET` against `AZURE_AUTHORITY_HOST`), workload identity
  (`AZURE_FEDERATED_TOKEN_FILE` client assertion), managed identity (`IDENTITY_ENDPOINT` +
  `IDENTITY_HEADER`, legacy `MSI_ENDPOINT` + `MSI_SECRET`, or IMDS with `AZURE_IMDS_ENDPOINT`
  override), and Azure CLI (`az account get-access-token`, `AZURE_CLI_PATH` override). Tokens
  are cached per source/scope until near expiry; response bodies and secrets are never echoed
  in errors.

## Remaining Gaps

- **Bedrock credential chain**: web identity (`AssumeRoleWithWebIdentity`), SSO/SSO cache,
  `credential_process` command output rotation beyond the expiry cache, cross-account role
  chaining beyond `source_profile`/`credential_source`, and reactive 401 refresh are not
  implemented. Credentials refresh between requests when their cached expiry nears.
- **Bedrock advanced features**: prompt caching `cachePoint` markers and server rejection
  self-heal, signed/redacted reasoning replay policy, `additionalModelRequestFields` for Claude
  thinking / Nova reasoningConfig, Claude output-ceiling detection, `AnthropicBedrock`
  InvokeModel route, Bedrock Mantle OpenAI Responses endpoint, model discovery/control plane
  APIs, context-window probing, inference-profile ARN resolution, and guardrail refusal
  detail extraction beyond stop reasons.
- **Gemini/Vertex OAuth**: external-account/workload-identity federation, encrypted service
  account keys, metadata project-id lookup (only file/config/env project ids resolve), and
  automatic 401 refresh/retry remain unported. Service-account JWT exchange, authorized-user
  ADC refresh, metadata fallback, and in-process token caching are implemented.
- **Gemini advanced features**: Interactions API, long-decode continuation tokens/hops,
  free-tier/standard-key/wrong-surface guidance text, model-family output-cap tables beyond
  the 65,535 default, full streaming continuation resume, exact upstream schema translator
  nuances for every union/ref edge case, and provider-specific catalog/health probes.
- **Azure identity**: client-certificate service principals, azd/PowerShell/VS Code/broker
  interactive sources, and the `azure-identity` SDK itself remain unported; the bounded chain
  covers client-secret env, workload identity, App Service/MSI/IMDS managed identity, and Azure
  CLI. The setup wizard/endpoint auto-detection/live `/models` discovery and Azure-specific
  doctor/auth diagnostics are not ported. Sovereign Azure host suffix detection is limited to
  `*.azure.com`.
- **Config/profile propagation**: `auxiliary.<task>` routes parse and merge native
  `region/deployment/api_version/auth_mode/credentials/profile/project_id/entra_scope`
  (with `deployment_name`, `azure_api_version`, `credentials_path`/`credentials_file`,
  `aws_profile`, and `entra.scope` aliases) over the main `NativeConfig`, and CLI/gateway/RPC/
  cron/delegation auxiliary builders pass the main native config. The generated schema and
  `KEYS` inventory include the `model.*` native keys and auxiliary route native keys. Remaining:
  auxiliary routes do not carry Bedrock guardrail settings, and delegation route configs do not
  have their own native fields beyond inheriting the main config.
- **Request policy/traces**: request traces capture JSON bodies but not signed headers or
  raw event-stream bytes; Bedrock cache/reasoning policy and Gemini long-decode policy are
  not in `request_policy.rs`. Provider `default_max_tokens` / fixed-temperature application
  remains unported as before.
- **Schema/type arrays**: sanitized legacy Gemini schema translation covers common unions,
  nullability, enums and required pruning but may differ from upstream on exotic nested
  constraints.

## Tests

- `cargo test -p hermes-providers` (core provider/config/policy tests plus new registry tests)
- `cargo test -p hermes-config --lib parses_native_provider` and schema tests covering
  `model.*` native keys and `auxiliary.<task>` route keys
- Provider unit tests in `crates/providers/src/native/{aws,google,azure}.rs` cover credential
  precedence, caching, near-expiry refresh, expired-credential rejection, and failure redaction
  with map-backed env + scripted HTTP and temp credential files; `auxiliary.rs` tests native
  propagation/override merging.
- `cargo test -p hermes-cli --test native_providers` — loopback tests covering:
  - Bedrock SigV4 (independent signature verification, colon-encoded model path), profile
    credential file + session token, bearer auth, Converse tool round-trip, ConverseStream
    binary eventstream decode, HTTP 403 and incomplete-stream errors
  - Bedrock ECS credential endpoint, IMDSv2 token/role/credential flow, and STS
    `AssumeRole` cached credentials (profile `credential_process` is covered by the provider
    unit tests)
  - Gemini generateContent tool call + thought-signature replay, SSE streaming usage/thoughts,
    API-key auth, 401 error handling
  - Vertex native bearer auth + publisher path + thinkingConfig, service-account JWT
    exchange at a loopback `token_uri`, metadata token fallback via `GCE_METADATA_HOST`
  - Azure Foundry API-key/`api-key`/deployment/api-version, legacy deployment path preserving
    base query, Entra bearer + Responses auto-upgrade, Anthropic-style Azure route, and
    client-secret chain token minting against a loopback authority host
- Existing OpenAI, Anthropic, Responses, custom-provider and request-quirk CLI tests were run
  and remain green.

## Native credential and runtime-route seams (this slice)

- **AWS web identity** (`crates/providers/src/native/aws.rs`): profile `web_identity_token_file`
  with `role_arn`/`role_session_name`, and environment `AWS_WEB_IDENTITY_TOKEN_FILE` +
  `AWS_ROLE_ARN` (+ `AWS_ROLE_SESSION_NAME`), exchange the OIDC token through unsigned STS
  `AssumeRoleWithWebIdentity` with expiry-aware caching and redacted errors; missing/unreadable
  token files fail without echoing token material.
- **Vertex metadata project id** (`crates/providers/src/native/google.rs`): when
  `GCE_METADATA_HOST`/`GCE_METADATA_IP` is configured, `computeMetadata/v1/project/project-id`
  (with `Metadata-Flavor: Google`) fills a missing project id after env/config/ADC and is cached;
  route base-URL completion uses it.
- **Provider-derived runtime route settings** (`crates/providers/src/route_settings.rs`):
  - `runtime_base_url`: Kimi `sk-kimi-*` keys route to `https://api.kimi.com/coding`, LM Studio
    normalizes to `/v1`, Actual normalizes hosted/loopback roots to `/v1`, Z.AI honors a cached
    `providers.zai.detected_endpoint` matching the key hash and `coding-first` probe order;
    wired into `custom::builtin_route` / `builtin_route_pooled` and auxiliary route resolution.
  - `default_max_tokens`: provider profile caps (Kimi 32000, Meta 16384, NVIDIA 16384, Qwen 65536,
    OpenCode Go `mimo-v2.5-pro` 131072) applied to Chat Completions requests when no explicit cap
    is set.
  - `fixed_temperature`: Kimi/OpenAI reasoning families/Gemini 3.6+ omit temperature; Arcee
    Trinity Large Thinking pins 0.5; applied to auxiliary chat request `extra_body` (with user
    `model.default_headers` now threaded over provider/custom defaults on auxiliary routes).
  - `Credential::runtime_base_url`: Nous rows route to their inferred base URL; auxiliary pool
    leases use the provider-aware credential base URL.
- **Auxiliary header propagation**: `auxiliary::apply_for_native_with_headers` /
  `resolve_for_native_with_headers` merge user `model.default_headers` over provider/custom
  headers for compression, background review, delegation and auxiliary task routes; all existing
  wrappers remain and delegate with an empty header list.

### Tests (new)

- `crates/providers/src/native/aws.rs`: profile + environment web-identity STS exchange, body
  assertions, caching and missing-token-file redaction.
- `crates/providers/src/native/google.rs`: loopback metadata project-id lookup/header/cache and
  Vertex base-URL completion.
- `crates/providers/src/route_settings.rs`: Kimi/LM Studio/Actual runtime URLs, Z.AI cached
  endpoint key/order checks, default max-token table/override, and fixed/omitted temperature
  families.
- `crates/providers/src/auxiliary_client.rs`: loopback auxiliary request observes user
  `model.default_headers`, omits Kimi temperature and applies Arcee's 0.5 temperature.

Remaining native gaps: web identity STS region/endpoint overrides beyond standard AWS env vars,
SSO/SSO cache, cross-account role chaining beyond `source_profile`/`credential_source`, reactive
401 refresh, Bedrock advanced cache/reasoning policy, Gemini workload identity federation, Azure
client certificates/interactive sources, and default metadata-host project lookup (the bounded
lookup requires an explicit metadata host override).

## Native credential depth (slice 2)

- **AWS STS overrides** (`crates/providers/src/native/aws.rs`): `AssumeRole` and
  `AssumeRoleWithWebIdentity` resolve STS region/endpoint through a shared `sts_config`
  helper honoring `AWS_ENDPOINT_URL_STS`, `AWS_STS_ENDPOINT`, profile `sts_endpoint` /
  `endpoint_url`, `AWS_ENDPOINT_URL`, `AWS_STS_REGION`, profile `sts_region`, the standard
  region variables/profile `region`, and `AWS_STS_REGIONAL_ENDPOINTS=legacy` (profile
  `sts_regional_endpoints` accepted) which switches the default endpoint to
  `https://sts.amazonaws.com`. The signing region is part of the assume-role cache key.
- **Google default metadata project lookup** (`crates/providers/src/native/google.rs`):
  project-id lookup now falls back to the default GCE metadata host
  (`http://metadata.google.internal/computeMetadata/v1/project/project-id`) with a bounded
  1 s timeout when no project id came from env/config/ADC; `GCE_METADATA_HOST` /
  `GCE_METADATA_IP` still override it. Successful lookups are cached by host.
- **Azure client certificate and azd sources** (`crates/providers/src/native/azure.rs`):
  `AZURE_CLIENT_CERTIFICATE_PATH` (unencrypted PEM certificate + PKCS#8/PKCS#1 RSA key)
  mints an RS256 client assertion with `x5t` (SHA-1 of the certificate DER) and posts the
  standard `client_credentials` grant with `client_assertion_type=jwt-bearer`, cached by
  endpoint/client/certificate hash/scope. A non-empty `AZURE_CLIENT_CERTIFICATE_PASSWORD`
  fails closed (encrypted PEM/PFX unsupported) without echoing secrets. The chain also
  accepts a bounded `azd auth token --output json --scope ...` source (`AZD_CLI_PATH`
  override) after Azure CLI.
- **Qwen message preprocessing** (`request_policy::prepare_messages` + Chat Completions):
  `qwen-oauth` routes normalize message content to text/image part arrays and mark the
  first system message with ephemeral `cache_control`, matching `QwenProfile.prepare_messages`.

### Tests (slice 2)

- `native::aws::tests::sts_profile_region_endpoint_and_legacy_overrides_apply`
- `native::google::tests::default_metadata_host_project_lookup_is_bounded_and_cached`
- `native::azure::tests::client_certificate_chain_mints_jwt_assertion_and_caches`,
  `azd_cli_token_is_parsed_and_cached`
- `request_policy::tests::qwen_prepare_messages_normalizes_parts_and_marks_system_cache`
- `crates/cli/tests/provider_request_quirks.rs` qwen loopback body-shape test.

Remaining native gaps: web identity STS region/endpoint overrides beyond standard AWS env vars,
SSO/SSO cache, cross-account role chaining beyond `source_profile`/`credential_source`, reactive
401 refresh, Bedrock advanced cache/reasoning policy, Gemini workload identity federation, Azure
client certificates/interactive sources, and default metadata-host project lookup (the bounded
lookup requires an explicit metadata host override).

## Native credential depth (slice 3)

- **AWS SSO profiles and cache** (`crates/providers/src/native/aws.rs`): `sso_session` /
  `sso-session <name>` config sections plus legacy `sso_start_url`/`sso_region` profiles resolve
  cached SSO access tokens from `~/.aws/sso/cache` (or `AWS_SSO_CACHE_DIR`; SHA-1 start-url /
  session filenames plus a bounded JSON scan matching `startUrl`), fail closed on expired or
  missing tokens without echoing token material, and exchange them through `GET
  {endpoint}/federation/credentials` (`x-amz-sso_bearer_token`, endpoint overrides
  `AWS_ENDPOINT_URL_SSO` / `AWS_SSO_ENDPOINT` / profile `sso_endpoint`) with expiry-aware caching.
  Cross-account `role_arn` + `source_profile` profiles can now chain off an SSO source profile.
- **Bedrock reactive 401 refresh** (`crates/providers/src/model/bedrock.rs`,
  `native::clear_aws_cache`): a 401 on a SigV4-signed Converse/ConverseStream/summary request
  clears the AWS credential cache, re-resolves the credential chain once and retries the same
  request; bearer auth is unchanged and a second 401 fails normally.
- **Gemini/Vertex workload identity federation** (`crates/providers/src/native/google.rs`): ADC
  `external_account` credentials support file- or URL-sourced subject tokens (URL headers and
  JSON `format.subject_token_field_name`), exchange at `token_url` with the standard token-exchange
  form (`grant_type=urn:ietf:params:oauth:grant-type:token-exchange`), optionally call
  `service_account_impersonation_url` with the federated bearer, cache by credential fingerprint
  and subject-token digest, and redact failure bodies/tokens.
- **Azure credential sources and encrypted certificates** (`crates/providers/src/native/azure.rs`,
  `crates/providers/src/native/azure/cert.rs`): a bounded PowerShell `Get-AzAccessToken` source
  (Windows default, `AZURE_POWERSHELL_PATH` override, 10 s timeout, parsed `Token`/`ExpiresOn` and
  cached), and PBES2-encrypted PKCS#8 PEM client keys (PBKDF2-HMAC-SHA1/256/384/512 + AES-128/192/
  256-CBC, `AZURE_CLIENT_CERTIFICATE_PASSWORD`) decrypt in-tree and mint the same RS256
  client-assertion grant. PFX/PKCS#12 and unsupported encrypted forms fail closed; password given
  with an unencrypted PEM key still fails closed.
- **Request-policy edges** (`crates/providers/src/model/gemini.rs`,
  `crates/providers/src/auxiliary_structured_output.rs`, `auxiliary_client.rs`,
  `model.rs::take_extra_body_key`): Gemini `maxOutputTokens` headroom now raises the cap only when
  thinking actually consumes output tokens (hidden thoughts / zero thinking budget keep a small
  caller cap). Auxiliary requests drop provider-profile-declared unsupported `response_format`
  types up front (including custom routes whose base URL maps to a profiled provider), retry once
  without `response_format` on a 400/422 structured-output rejection, and memoize capability
  rejections per route/model so later calls omit the field before the first request.

### Tests (slice 3)

- `native::aws::tests::sso_cache_profile_exchanges_cached_token_and_chains_role`
- `native::google::tests::external_account_workload_identity_exchanges_and_impersonates`,
  `external_account_url_subject_token_honors_headers_and_json_format`
- `native::azure::tests::powershell_token_is_parsed_and_cached`,
  `encrypted_pkcs8_client_certificate_decrypts_and_mints_assertion`;
  `native::azure::cert::tests::aes_decrypts_a_known_fips_197_block`
- `model::gemini::tests::thinking_headroom_only_applies_when_thoughts_consume_output_tokens`
- `auxiliary_structured_output::tests::*` and
  `auxiliary_client::tests::structured_output_rejection_retries_once_and_remembers_capability`
- `crates/cli/tests/native_providers.rs`:
  `bedrock_reactive_401_refreshes_credentials_and_retries_once` and
  `vertex_workload_identity_federation_uses_loopback_sts_and_impersonation`.

Remaining native gaps: AWS SSO device-auth/token refresh write-back (cached CLI tokens are read,
expired ones require `aws sso login`), `credential_process` rotation beyond expiry caching, AWS
profile web-identity custom durations, Azure VS Code/broker interactive sources and PFX/PKCS#12
certificates, Gemini external-account AWS `environment_id` / workforce options, Bedrock/Gemini
advanced cache/reasoning policies, and auxiliary structured-output downgrade-to-`json_object`
(the port strips the field like upstream).

## Native credential and cache-policy depth (slice 4)

- **AWS web-identity custom durations** (`crates/providers/src/native/aws.rs`):
  `AssumeRoleWithWebIdentity` accepts `duration_seconds` /
  `web_identity_duration_seconds` from the shared profile (or
  `AWS_ROLE_DURATION_SECONDS` / `AWS_WEB_IDENTITY_DURATION_SECONDS`, with profile
  first), validates the STS `900..=43200` range before any HTTP call, sends the
  resolved `DurationSeconds` (default 3600), and includes it in the cache key so
  changing the duration cannot reuse credentials cached for another lifetime.
- **Google external-account AWS federation and workforce options**
  (`crates/providers/src/native/google.rs`, shared signing helper in
  `crates/providers/src/native/aws.rs`):
  - ADC `external_account` credentials with `credential_source.environment_id:
    "aws1"` (or a `regional_cred_verification_url`) resolve AWS credentials from
    environment keys or a credential-source URL (JSON credentials or a role
    listing followed by the role credential URL), resolve the region from
    `AWS_REGION`/`AWS_DEFAULT_REGION`, `region_url` (availability-zone suffix
    stripped), or the verification URL host, and sign a GET
    `GetCallerIdentity` request with SigV4 (`sts` service, optional session
    token, `x-goog-cloud-target-resource` audience header). The serialized AWS
    request JSON becomes the subject token, with the default subject token type
    `urn:ietf:params:aws:token-type:aws4_request`.
  - `workforce_pool_user_project` forwards the Google STS `options` form field
    (`{"userProject": ...}`); cache keys include the workforce option and token
    type. AWS subject tokens are constructed lazily inside the cached-token
    exchange, so repeat calls reuse the cached access token instead of
    re-signing with a new timestamp. Unsupported `environment_id` values fail
    closed without network I/O, and errors never echo tokens or secrets.
- **Bedrock prompt-caching policy and server-verdict self-heal**
  (`crates/providers/src/model/bedrock/cache_point.rs`,
  `crates/providers/src/model/bedrock.rs`):
  - `cachePoint: {"type": "default"}` markers are added for Claude and Nova
    models (`anthropic.claude`, `amazon.nova`) on system, `toolConfig.tools`,
    and the second-newest message (none for other families).
  - A `ValidationException` naming a rejected cachePoint placement
    (`#/toolConfig/tools/...`, `#/system/...`, `#/messages/...`) records the
    verdict per model/placement in-process, strips only that placement from
    the request body, and retries once; later requests for that model omit the
    rejected placement while keeping the accepted markers. Unrelated
    validation errors and rejections with no marker to strip are not retried.
    `reset_bedrock_cache_point_rejections()` clears verdicts for tests.

### Tests (slice 4)

- `native::aws::tests::web_identity_custom_duration_is_validated_and_sent_to_sts`
- `native::google::tests::external_account_aws_environment_id_signs_subject_and_forwards_workforce_options`,
  `external_account_aws_credential_url_and_region_url_are_used`
- `model::bedrock::cache_point::tests::*` and
  `model::bedrock::tests::converse_prompt_cache_markers_apply_to_supported_families_only`
- `crates/cli/tests/native_providers.rs`:
  `bedrock_cache_point_rejection_drops_only_the_rejected_placement_and_retries`

Remaining native gaps (slice 4): AWS SSO device-auth/token refresh write-back
(cached CLI tokens are read; expired ones still require `aws sso login`) and
`credential_process` rotation beyond expiry caching; Azure VS Code/broker
interactive sources and PFX/PKCS#12 certificates; Gemini Interactions API,
long-decode continuation, and full schema edge cases; Bedrock advanced
`additionalModelRequestFields`/context-probe/inference-profile ARN resolution,
AnthropicBedrock/Mantle routes, and guardrail refusal detail extraction; Azure
live `/models` discovery and setup wizard; auxiliary routes still do not carry
Bedrock guardrail settings.
