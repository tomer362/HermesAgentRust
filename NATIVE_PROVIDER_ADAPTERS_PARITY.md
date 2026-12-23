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
- Auth:
  - `AWS_BEARER_TOKEN_BEDROCK` / route key -> `Authorization: Bearer`
  - SigV4 (`AWS4-HMAC-SHA256`) with `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` +
    optional `AWS_SESSION_TOKEN`
  - named profile credentials from `~/.aws/credentials` (or `model.credentials` /
    `AWS_SHARED_CREDENTIALS_FILE`) and region from `~/.aws/config` (or `model.profile` /
    `AWS_PROFILE`), with standard `AWS_REGION` / `AWS_DEFAULT_REGION` precedence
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
  - credential file `model.credentials` may contain `access_token`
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

## Remaining Gaps

- **Bedrock credential chain**: IMDS/ECS/Lambda role credentials, web identity, SSO,
  `credential_process`, assume-role, and automatic credential refresh are not implemented.
  Static env keys, bearer tokens, and shared credentials/config files are supported.
- **Bedrock advanced features**: prompt caching `cachePoint` markers and server rejection
  self-heal, signed/redacted reasoning replay policy, `additionalModelRequestFields` for Claude
  thinking / Nova reasoningConfig, Claude output-ceiling detection, `AnthropicBedrock`
  InvokeModel route, Bedrock Mantle OpenAI Responses endpoint, model discovery/control plane
  APIs, context-window probing, inference-profile ARN resolution, and guardrail refusal
  detail extraction beyond stop reasons.
- **Gemini/Vertex OAuth minting**: Vertex service-account JWT exchange, ADC refresh, and
  `google-auth` token caching are not implemented; callers must supply an access token/bearer
  or API key. No automatic 401 refresh/retry.
- **Gemini advanced features**: Interactions API, long-decode continuation tokens/hops,
  free-tier/standard-key/wrong-surface guidance text, model-family output-cap tables beyond
  the 65,535 default, full streaming continuation resume, exact upstream schema translator
  nuances for every union/ref edge case, and provider-specific catalog/health probes.
- **Azure identity**: `azure-identity` `DefaultAzureCredential` chain (client secret certs,
  workload identity, managed identity, Azure CLI/azd/PowerShell/broker), token minting and
  refresh are not implemented in-process; only an explicit bearer token is supported for
  `auth_mode: entra_id`. The setup wizard/endpoint auto-detection/live `/models` discovery and
  Azure-specific doctor/auth diagnostics are not ported. Sovereign Azure host suffix detection
  is limited to `*.azure.com`.
- **Config/profile propagation**: `auxiliary.<task>` routes do not parse native
  `region/deployment/api_version/credentials` fields (they fall back to environment/profile
  defaults), and the generated config schema inventory does not list the new `model.*` native
  keys even though `ModelConfig` reads them. Delegated children inherit native settings only
  on the inherited build path, not their own pinned native routes.
- **Request policy/traces**: request traces capture JSON bodies but not signed headers or
  raw event-stream bytes; Bedrock cache/reasoning policy and Gemini long-decode policy are
  not in `request_policy.rs`. Provider `default_max_tokens` / fixed-temperature application
  remains unported as before.
- **Schema/type arrays**: sanitized legacy Gemini schema translation covers common unions,
  nullability, enums and required pruning but may differ from upstream on exotic nested
  constraints.

## Tests

- `cargo test -p hermes-providers` (core provider/config/policy tests plus new registry tests)
- `cargo test -p hermes-config --lib parses_native_provider`
- `cargo test -p hermes-cli --test native_providers` — loopback tests covering:
  - Bedrock SigV4 (independent signature verification, colon-encoded model path), profile
    credential file + session token, bearer auth, Converse tool round-trip, ConverseStream
    binary eventstream decode, HTTP 403 and incomplete-stream errors
  - Gemini generateContent tool call + thought-signature replay, SSE streaming usage/thoughts,
    API-key auth, 401 error handling
  - Vertex native bearer auth + publisher path + thinkingConfig
  - Azure Foundry API-key/`api-key`/deployment/api-version, legacy deployment path preserving
    base query, Entra bearer + Responses auto-upgrade, Anthropic-style Azure route
- Existing OpenAI, Anthropic, Responses, custom-provider and request-quirk CLI tests were run
  and remain green.
