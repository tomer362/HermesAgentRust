# Media and speech tools — parity scope and remaining gaps

Upstream sources at pinned `403e21026342e4fb5856fee10926213e10b9e678`:
`tools/image_generation_tool.py`, `tools/image_generation_catalog.py`,
`tools/image_generation_managed.py`, `tools/image_source.py`,
`tools/vision_tools.py`, `tools/vision_tools_image_prep.py`,
`tools/vision_tools_history_budget.py`, `tools/video_generation_tool.py`,
`agent/image_gen_provider.py`, `agent/image_gen_registry.py`,
`agent/video_gen_provider.py`, `agent/video_gen_registry.py`,
`agent/tts_provider.py`, `agent/tts_registry.py`,
`agent/transcription_provider.py`, `agent/transcription_registry.py`,
`speech/command_provider.py`, `speech/synthesis/*`, `speech/transcription/*`,
`tools/managed_tool_gateway.py`, `tools/tool_backend_helpers.py`,
`tools/fal_common.py`, `tools/tts_tool.py`, `tools/tts_elevenlabs_voices.py`,
`tools/toolsets.py`, `hermes_cli/config_defaults.py` and the bundled
`plugins/image_gen/*`, `plugins/video_gen/*` provider manifests at the pinned commit.

This branch deepens the model-facing media/speech slice with injectable provider/gateway/command
seams, pure-Rust raster codecs, native Anthropic/Gemini request shapes, video container metadata,
and additional speech provider wire subsets. Every external call remains confined by the shared
media policy (`data:`, `http(s):`, `file://`, local path validation, credential-read guard,
SSRF private-address blocking with `HERMES_ALLOW_PRIVATE_URLS` /
`security.allow_private_urls`, bounded responses and redaction).

## Implemented

- **Config parsing** (`crates/config/src/media.rs`): `image_gen`, `video_gen`, `tts`, `stt`,
  `auxiliary.vision`, `vision.embed_target_bytes` and `security.allow_private_urls`, with upstream
  defaults and permissive fallback for wrong-typed values. Adds `use_gateway` selections,
  `video_gen.{fal,xai}.download_output`, `tts.deepinfra`, `tts.providers.<name>` /
  `stt.providers.<name>` command-provider declarations (type/command/timeout/format/output_format/
  max_text_length/voice_compatible/env_passthrough/normalize/language/model/voice/speed) and legacy
  `<section>.<name>` command blocks for non-builtin names. Built-in provider names are never
  treated as command providers. Adds `image_gen.{openrouter,xai,deepinfra,meta-ai}` endpoint/model
  sections and `image_gen.xai.storage` / `video_gen.xai.storage`
  (`enabled`/`public_url`/`expires_after` with the upstream coercion and 30-day cap).
  Adds `video_gen.deepinfra.{model,base_url}`, `stt.streaming`, `stt.openai.streaming_model`,
  and `stt.{cloud_trim_silence,cloud_trim_threshold_db,cloud_trim_keep_ms}` with upstream
  defaults (`false`, `gpt-live-transcribe`, `true`, `-40`, `300`).
- **Shared media policy** (`crates/tools/src/media.rs`): unchanged credential/SSRF/output-path
  guards plus a public `download_url` chokepoint used by local video output downloads.
- **Pure-Rust image codec** (`crates/tools/src/image_codec.rs`): PNG (non-interlaced 8-bit gray/
  RGB/palette/gray-alpha/RGBA) and uncompressed 24/32-bit BMP decode, PNG encode (opaque images use
  RGB), bilinear resize/thumbnail, region crop with clamped bounds and zero-area errors naming the
  real dimensions, vision downscale/byte-cap resizing, coordinate-disclosure scale notes, and
  `shrink_data_url` / `fit_inline_budget` for FAL's 3.5 MB inline-source budget (used by both
  `image_generate` edits and `video_generate` FAL/declared-budget providers).
- **Provider registry and plugin discovery** (`crates/tools/src/media_providers.rs`):
  `MediaProviderRegistry` with async `ImageGenProvider`, `VideoGenProvider`, `TtsProvider` and
  `SttProvider` trait seams, name normalization, sorted lookup, re-registration overwrite and
  built-in collision rejection; `discover_media_plugins` scans
  `plugins/{image_gen,video_gen,tts,stt}/<name>/plugin.yaml|yml|plugin.json` with
  `plugins.enabled`/`plugins.disabled` selection. `ImageGenerate`, `VideoGenerate`,
  `TextToSpeech`, `TranscribeAudio` and `Tools` accept injected registries/gateways/command
  runners (`with_providers`, `with_managed_gateway`, `with_command_runner`, `with_seams`,
  `Tools::with_media_providers` / `with_managed_gateway` / `with_media_command_runner`).
  Image creative controls are filtered to provider-declared `capabilities().creative_controls`;
  video providers declaring `max_inline_image_chars` get inline budget fitting.
- **Managed gateway seams** (`media_providers.rs` + image/video/speech dispatch): injectable
  `ManagedGateway` trait with `EnvManagedGateway` (`TOOL_GATEWAY_USER_TOKEN`,
  `<VENDOR>_GATEWAY_URL`, `TOOL_GATEWAY_DOMAIN`, `TOOL_GATEWAY_SCHEME`) and
  `NoManagedGateway`. Strict selection semantics: `provider: nous` routes managed-only (missing
  route yields the upstream selection error naming the section and `hermes tools`); vendor
  selections route direct-only; unset selections autodetect direct then managed. Managed FAL
  queue gateway submits with the Nous token, retries a 429 with `retryAfter <= 30s` once under a
  fresh idempotency key, preserves `BILLING_ERROR` details, translates 4xx/429/403 to upstream
  remediation copy (including the Krea/Portal duplicate-model routing helper for managed image
  models: FAL catalog, Krea ids -> built-in `krea` provider, other model ids -> registered `nous`
  provider). Managed OpenAI audio routes `tts.provider: nous` / `stt.provider: nous` through
  `{gateway_origin}/v1`, coercing unsupported TTS models to `gpt-4o-mini-tts`, ignoring direct
  keys under an explicit `nous` selection, and translating managed audio errors.
- **Built-in Krea provider + FAL fallback** (`image_krea.rs`, `config/src/media.rs`):
  `image_gen.provider: krea` (direct key/loopback base URL) and managed `nous` Krea routes
  (`KREA_GATEWAY_URL`, strict selection through `resolve_krea_gateway`), async
  `/generate/image/krea/...` submit + `/jobs/{id}` polling, Krea 3 generate/edit payloads
  (`image_urls`, 1K/2K resolution, thinking mode), Krea 2 style-reference payloads
  (creativity/slider validation, style-ref objects), managed unsupported LoRA/moodboard
  fail-fast, Enhance upscale pass (`/generate/enhance/krea/enhance`, best effort), and the
  upstream FAL fallback seam when a managed/auto Krea submit is unreachable or answered 429
  before creating a job (`image_gen.krea.fallback_to_fal`, default on; `fallback_from`,
  `fallback_reason`, `note` envelope fields; source-image requests never fall back).
- **Built-in external image providers + result cache** (`image_external.rs`): OpenRouter
  chat-completions image protocol (reference `image_url` parts, `image_config.aspect_ratio`,
  default/fallback model chain, attribution headers) and the Dedicated Image API
  (`/images/generations` with curated model metadata, exact aspect-ratio mapping, resolution/
  quality/background/output_format/compression/seed/n filtering, live `/images/models` surface
  probe, usage/cost extras); xAI `/images/generations` + `/images/edits` with live
  `/image-generation-models` catalog cache, image-capable edit-model validation, storage options
  and `public_url` preference; DeepInfra live `image-gen`-tagged `/models` catalog selection and
  text-only `/images/generations`; Meta Model API `muse-image` with auth aliases, known-model
  validation and `revised_prompt`. Base64 results and best-effort URL results are materialized in
  `<profile>/cache/generated/images` through the shared SSRF/size policy
  (`media::save_generated_image_*`); Krea result URLs now use the same local cache with bare-URL
  fallback.
- **Managed audio gateway 429 retry** (`media_providers.rs`, `speech.rs`): managed OpenAI-audio
  gateway 429 responses carrying a `Retry-After` header or `error.retryAfter` / `retry_after` /
  `retry_after_ms` body field at or under the 30s cap retry once after sleeping through the
  injectable `MediaSleeper` (`TextToSpeech::with_sleeper` / `TranscribeAudio::with_sleeper`),
  for both `/audio/speech` and `/audio/transcriptions`.
- **Transcription audio preprocessing** (`speech_audio.rs`): injectable `SttAudioProcessor`
  seam (`TranscribeAudio::with_audio_processor`) with a production `ffmpeg`/`ffprobe`
  implementation (16 kHz mono m4a encode, duration probe, segment split), `.silk` conversion
  through the `HERMES_SILK_CONVERT_COMMAND` template or the upstream pilk guidance error,
  `stt.providers.<name>.normalize: true` transcoding before command-provider dispatch,
  container-rejection/5xx single transcode retry on OpenAI-compatible uploads, and the upstream
  per-provider upload caps with re-encode-then-segment fallback (`segments` envelope field) for
  files over 25 MB/500 MB/5 GB caps or OpenAI/Mistral duration caps; joined segment transcripts
  preserve order and empty segments are skipped. Cloud pre-upload silence trimming
  (`stt.cloud_trim_silence` default on, `stt.cloud_trim_threshold_db` -40, `stt.cloud_trim_keep_ms`
  300) runs through `SttAudioProcessor::trim_silence_for_cloud` with the upstream 12s minimum
  input gate, 10% saving threshold and scaled all-silence guard, only for built-in cloud
  providers (command/plugin paths keep original bytes). `FfmpegSttAudioProcessor::split_audio`
  runs ffmpeg `silencedetect` and places cuts at silence midpoints inside the upstream
  `min(60s, target/4)` lookback (`parse_silence_midpoints` / `cut_points`), falling back to the
  duration-target `-segment_time` path when no silence is detected. CAF voice notes convert to
  WAV before remote/command/plugin uploads through `SttAudioProcessor::caf_to_wav` (`ffmpeg` then
  `afconvert` fallback, `HERMES_AFCONVERT_BINARY` override) while local providers handle CAF
  natively; local command runs normalize non-WAV/AIFF/AIF inputs to WAV through
  `SttAudioProcessor::prepare_local_audio` (`ffmpeg`). `TranscribeAudio::transcribe_file_with_local_fallback`
  and `speech::transcribe_audio_file` expose the configured-provider-plus-local-command fallback
  for non-tool surfaces, and the gateway router auto-transcribes inbound voice notes through
  `inbound_transcription.rs` (`is_stt_audio_attachment` rules, path/content dedupe, transcript /
  empty-transcript / failure / disabled notes, `GatewaySettings.stt_enabled` /
  `stt_echo_transcripts` parsing and `🎙️ "..."` echo) with an injectable `VoiceTranscriber` seam
  whose default drives the shared tool.
- **DeepInfra live catalog + streaming transcription seam** (`deepinfra_catalog.rs`,
  `speech_streaming.rs`, `speech.rs`, `crates/config/src/media.rs`): one cached (300s TTL,
  60s negative cache, API-key fingerprint) `GET {base}/models?filter=true&sort_by=hermes`
  catalog helper with surface-tag filtering (`image-gen`/`video-gen`/`tts`/`stt`/`chat` legacy
  fallback) is shared by image, video, TTS and STT; DeepInfra STT/TTS resolve an unpinned model
  from the live `stt`/`tts` catalog and keep the honest no-model error when unreachable.
  `speech_streaming.rs` ports the stateful 16k s16le `Resampler` (box-average downsampling,
  linear interpolation upsampling, carried tail), provider URL builders, OpenAI Realtime
  (`session.update`, resampled 24k `input_audio_buffer.append`, partial/completed deltas,
  buffer-too-small empty success), xAI live STT (`transcript.created` backlog flush,
  `transcript.partial` speech_final/is_final stitching, `audio.done`) and ElevenLabs realtime
  (`input_audio_chunk` commit on end, partial/committed/ending events) wires behind injectable
  `StreamingConnector` / `StreamingConnection` seams and the bundled `tokio-tungstenite`
  `TungsteniteStreamingConnector`, gated by `stt.streaming` (default off) and
  `stt.openai.streaming_model` (default `gpt-live-transcribe`); explicit managed `nous` STT
  never opens a Realtime socket, and `finalize` waits up to the upstream 20s deadline through
  an injectable timeout (`finalize_with_timeout` for deterministic timeout tests).
- **Video output retry/cache seam + DeepInfra video provider** (`video_output.rs`,
  `video_generate.rs`, `deepinfra_catalog.rs`, `crates/config/src/media.rs`):
  `VideoOutputDownloader` / `RetryingVideoOutputDownloader` downloads provider output URLs
  through the shared SSRF/size policy with the upstream video retry ladder (`DownloadPolicy::
  VIDEO`, 3 attempts, 2s/4s exponential backoff through an injectable `MediaSleeper`), caches
  under a deterministic URL-fingerprint filename in `<profile>/cache/generated/videos`, reuses
  non-empty cached files, refreshes empty/removed entries, and returns `None` on exhausted
  retries so envelopes keep the provider URL (`VideoGenerate::with_video_output_downloader`).
  New built-in `video_gen.provider: deepinfra` (`video_gen.deepinfra.model`/`base_url`,
  `DEEPINFRA_API_KEY`/`DEEPINFRA_BASE_URL`/`DEEPINFRA_VIDEO_MODEL`) selects the first live
  `video-gen`-tagged model when unpinned, posts the OpenAI-compatible `/videos` body
  (`model`/`prompt`/`seconds` string/`size`/`negative_prompt`/`aspect_ratio`/`image_url`/`seed`),
  polls `/videos/{id}` to completed/succeeded/failed/error/cancelled/canceled, materializes
  `data[].url` locally best-effort or falls back to `GET /videos/{id}/content` saved in the
  video cache, reports `job_id`/modality/duration/provider, and exposes the upstream DeepInfra
  capabilities (text/image, 3 ratios, 480p/720p/1080p, 1-10s, negative prompt + seed).
- **Local speech runtime + tag rewrite/fallback seams** (`speech_local.rs`, `speech_tags.rs`):
  NeuTTS/KittenTTS/Piper now run through explicit staged-output runtime commands
  (`tts.<provider>.command` with `{text_path}`/`{output_path}`/`{voice}`/`{model}`/`{speed}`/
  `{ref_audio}`/`{ref_text}` placeholders, hidden model output path, timeout and scrubbed env,
  atomic move only on success, honest missing-command error); `stt.local.command` joins
  `HERMES_LOCAL_STT_COMMAND` as the local STT runtime template. xAI `tts.xai.auto_speech_tags`
  and Gemini `tts.gemini.audio_tags` route through an injectable `SpeechTagRewriter` seam with
  a production `AuxiliarySpeechTagRewriter` (`tts_audio_tags` task) and deterministic local
  fallbacks (xAI `[pause]` pass, Gemini persona/transcript prompt composition with the upstream
  preamble and `{transcript}` substitution); rewrite failures/empty replies never fail
  synthesis.
- **TTS delivery pipeline** (`speech_delivery.rs`, `crates/config/src/media.rs`): pure-Rust
  audio container sniffing (`ogg`/`wav`/`mp3`/`aac`/`flac`/`m4a`/`mp4`/`webm`), `.ogg` container
  repair (transcode in place through an injectable `AudioPostProcessor` seam, else rename to the
  sniffed honest extension), `tts.delivery_profiles.<platform>` upload-limit overrides
  (discord/telegram/default + `max_file_bytes`/`safety_ratio`), platform Opus conversion
  (`HERMES_SESSION_PLATFORM` or `TextToSpeech::with_delivery_platform`, voice-bubble platforms
  `telegram`/`matrix`/`whatsapp`/`signal`), long-form chunk combining and delivery packing
  (conservative target groups, split-on-over-limit retry, `partNN` naming, fail-closed oversized
  chunks, cleanup of temporary/non-final artifacts), and the production `ffmpeg` post-processor
  over the injected `CommandRunner` seam (`TextToSpeech::with_delivery_processor`). Result
  envelopes now report the resolved `delivery_profile`, `combined_chunks` and final `file_paths`.
- **Vision history budgets + native multimodal attach** (`vision_history.rs`,
  `vision_analyze.rs`, `crates/config/src/media.rs`): `vision.max_calls_per_image` parsing
  (delegated-subagent default cap 3, main agent unlimited unless configured, 0 = unlimited),
  `vision.embed_target_bytes` clamped to 64 KiB..4 MiB, stable image identity (resolved local
  paths, fragment-stripped URLs, hashed data URLs; region crops share the same key), a bounded
  per-session tracker seam (`VisionHistoryBudget` / `MemoryVisionHistory` /
  `GlobalVisionHistory`, `VisionAnalyze::with_history_budget`) with atomic reservation and
  release on failed embeds, active-turn native duplicate refusal (`already_in_context`),
  and the `_multimodal` native tool-result fast path (`with_native_attach`,
  `with_native_turn_images`, `with_delegated_child`; `agent.image_input_mode`
  `native`/`text`/`auto` routing with the explicit-aux-vision override and catalog model
  capability check) that downscales oversized embeds to the history budget and embeds the image
  directly in the tool result.
- **xAI video storage options** (`video_generate.rs`, `video_xai.rs`, `image_external.rs`):
  both unified xAI generation and edit/extend submit the shared
  `video_gen.xai.storage` `storage_options` payload (filename/prefix, `public_url`,
  `expires_after`) and the unified response reports `public_url`/`temporary_url`,
  `storage_enabled`, file-output retention fields and token usage.
- **Vision image converter seam** (`vision_analyze.rs`): injectable `VisionImageConverter`
  (`VisionAnalyze::with_image_converter`, default `NoVisionImageConverter`) runs before
  region crop, downscale and embed-budget resizing on both analysis and native-attach paths
  when the built-in PNG/BMP codec cannot decode the source, rasterizing JPEG/WebP/HEIC/AVIF/
  TIFF/SVG into PNG when a converter supplies one (converted output must decode); with the
  default converter existing pass-through/guidance behavior is unchanged.
- **`image_generate`**: FAL.ai catalog subset (FLUX 2 Klein/Pro, Z-Image Turbo, Nano Banana
  Pro/2, GPT Image 1.5/2/2.5/2.6 tiers) with size-style families, supports/edit whitelists,
  queue submit + status/response polling, per-call opt-in Clarity upscale; local/data sources are
  guarded and downscaled to fit the 3.5 MB inline budget; OpenAI `/images/generations` and
  multipart `/images/edits` with GPT-Image-2 tier mapping, custom-model passthrough, base64 image
  caching and URL fallback; plugin/registered-provider dispatch for non-builtin providers and
  managed Krea/Portal model routing.
- **`vision_analyze` / `video_analyze`**: local/URL/data-URL validation, credential-read guard,
  region `[x1,y1,x2,y2]` crop before downscale (PNG/BMP) with crop-offset scale note, proactive
  downscale to the 20 MB cap and one retry after a size rejection with the 5 MB target, capability
  hints; OpenAI-compatible `/chat/completions`, native Anthropic Messages (`/v1/messages` with
  `x-api-key`, `anthropic-version`, base64 `image`/`video` source blocks) and native Gemini
  `generateContent` (`/v1beta/models/{model}:generateContent`, `x-goog-api-key`, camelCase
  `inlineData` parts, version-segment base URL normalization); reasoning/content extraction and
  upstream error classification. `video_analyze` also parses ISO-BMFF (`ftyp`/`mvhd`/`tkhd`/`stsd`)
  and WebM/EBML metadata (container, duration, width/height, codec) into `media.metadata`, and an
  optional `frame_count` extracts up to 8 evenly-spaced PNG frames through the injectable
  `CommandRunner` (`ffmpeg` by default) and sends them as image parts with `media.frames`.
- **`text_to_speech`**: deterministic spoken-text cleanup, provider-cap chunk splitting, OpenAI
  `/audio/speech` (instructions/speed and opus→mp3 format fallback), ElevenLabs audio and
  paginated `find_voices` (library/account), xAI `/tts`, Gemini `generateContent` PCM→WAV, MiniMax
  `t2a_v2` hex audio, Mistral Voxtral `/v1/audio/speech` JSON base64 audio, DeepInfra
  OpenAI-compatible `/audio/speech` raw audio (requires a pinned `tts.deepinfra.model`),
  Edge TTS through the configurable command seam `tts.edge.command`, user command providers
  (`tts.providers.<name>` / legacy blocks) with quote-aware shell rendering, staged output moved
  atomically, voice-compatible `[[audio_as_voice]]` media tag, plugin-registered TTS providers,
  and managed OpenAI audio routing. Output paths enforce the shared credential/traversal/`MEDIA:`
  policy; failed synthesis preserves existing files.
- **`transcribe_audio`**: local audio path validation (credential guard, symlink refusal, supported
  formats, 25 MB cap, empty/oversize errors), OpenAI/Groq/DeepInfra/Mistral multipart
  `/audio/transcriptions`, xAI `/stt` multipart, ElevenLabs `/speech-to-text` multipart,
  response text/JSON/Voxtral-prefix normalization, bounded retries and
  connection/timeout/API error envelopes; user command providers (`stt.providers.<name>`),
  the `HERMES_LOCAL_STT_COMMAND` / `local_command` path with language/model normalization and
  `.txt` output discovery, plugin-registered STT providers, and managed OpenAI audio routing.
- **`video_generate`**: FAL family routing subset (Pixverse v6, LTX 2.3/2.5, Seedance 2.0/Mini,
  Veo 3.1, Wan 3.0, Kling 3.0, MiniMax H3 Max) with duration enum/clamp, resolution/aspect
  filtering, duration string/int styles, image-to-video endpoint routing, queue polling and
  optional SeedVR upscale; xAI `/videos/generations` + `/videos/{id}` polling; OpenRouter
  `/videos` submit/poll/content download to the profile video cache; managed FAL queue gateway
  routing/error translation/retry; inline source budget downscaling; best-effort local output
  download for FAL/xAI (`video_gen.{fal,xai}.download_output`, default on; loopback provider
  endpoints only fetch loopback outputs so local fakes never reach the public network); registered
  video provider dispatch with capability-driven dynamic schema and `max_inline_image_chars`.
- **xAI video edit/extend** (`video_xai.rs`): `xai_video_edit` and `xai_video_extend` tools in
  the `video_gen` toolset (available when `video_gen.provider: xai` with credentials/loopback),
  public HTTPS `video_url` validation, `grok-imagine-video` payloads to `/videos/edits` and
  `/videos/extensions` with `video.url` + `x-idempotency-key`, edit duration omission, extend
  duration coercion/clamp `[1, 10]` (default 6), `/videos/{id}` polling, stored/temporary URL
  fields and local output download, upstream validation/provider-not-configured/error envelopes.
- **CLI defaults/labels/pickers**: configured profiles default-include `vision`, `image_gen` and
  `tts` in the CLI toolset resolution (matching upstream `hermes-cli` core) while unconfigured
  profiles keep the legacy six-toolset snapshot; explicit `platform_toolsets.cli` lists remain
  allowlists. Media toolset labels were updated and the provider picker gained Mistral Voxtral
  TTS, DeepInfra TTS and STT Local command rows beside the existing providers.
- **Media chokepoint and download retry seams** (`media.rs`, `vision_analyze.rs`): type sniffing
  now rejects cross-kind sources (an image passed as video, video/AVIF/HEIC bytes passed as
  image), classifies ISO-BMFF still-image brands before video `ftyp`, strips URL query/fragment
  before video/extension sniffing, and resolves image/video downloads through an injectable
  `MediaSleeper` retry seam (`DownloadPolicy`: images retry only 429/5xx/transport with 2s/4s
  backoff; videos retry all non-fatal failures; SSRF/size/redirect failures remain fail-fast).
  `auxiliary.vision.temperature` (default 0.1) is forwarded on OpenAI, Anthropic and Gemini
  request shapes, and `HERMES_VISION_DOWNLOAD_TIMEOUT` overrides
  `auxiliary.vision.download_timeout` with positive-finite validation.
- **OpenRouter video catalog depth** (`video_generate.rs`): `GET {base}/videos/models` is fetched
  with a 300s TTL cache and injectable clock, falling back to the upstream offline
  `minimax/hailuo-3-max` snapshot when unreachable. The active model's live limits drive the
  dynamic `video_generate` schema and payload clamping (nearest duration/resolution/aspect ratio,
  `generate_audio`/`seed` dropped when the model does not support them; unknown models pass
  through unclamped), requests carry upstream `HTTP-Referer`/`X-Title` headers, content downloads
  are bounded at 200 MB and reject non-video content types, and completed jobs expose
  `usage.cost`. External image providers now advertise declared `creative_controls` and
  `source_image_role: "style"` in the dynamic schema, and provider error types such as
  `no_model_available`/`missing_dependency` are preserved.
- **Speech text normalization + streaming TTS seams** (`speech_text.rs`,
  `speech_tts_streaming.rs`, `crates/config/src/media.rs`): the upstream deterministic
  `speech/synthesis/text_normalize.py` pipeline is ported in full (canonical reasoning-tag
  stripping, unterminated think tails, verifier footer, HTML-unescape/Markdown/Telegram markup,
  MEDIA-path removal, unit/currency/percent/degree/emoji symbol expansion, identifier-dense
  token silencing against the shared corpus, heading/sentence/whitespace smoothing, newline
  flattening and capped `prepare_spoken_text`) and wired into `text_to_speech` and dashboard
  `speak-stream`. `speech_tts_streaming.rs` ports `speech/synthesis/streaming.py`: think-aware
  `SentenceChunker` honoring `tts.streaming.min_len` (floor 1), one-shot 120s interruption latch
  with deterministic `mark_at`/`take_at` timestamps, per-sentence 16 MiB byte cap, OpenAI
  sample-rate header parsing (`X-Audio-Sample-Rate` / `Content-Type` `rate=`), provider
  resolution (`tts.streaming.provider` pin/`auto` priority `elevenlabs > gemini > openai > xai`,
  never swapping away from the configured provider, explicit managed `nous` excluded) and the
  OpenAI PCM (`response_format=pcm`, `consent_attestation`/`lang_code` extras, endpoint-reported
  rate), Gemini SSE (`streamGenerateContent?alt=sse`, `x-goog-api-key`, base64 PCM parts),
  ElevenLabs `pcm_24000` (`streaming_model_id` fallback) and xAI WebSocket
  (`text.delta`/`text.done`, `audio.delta`/`audio.done`, error envelopes, cap, clean close)
  wires behind injectable `StreamingTtsHttp` / `StreamingTtsWebSocketConnector` seams with a
  bounded `reqwest` HTTP transport and the bundled `tokio-tungstenite`
  `TungsteniteStreamingTtsWebSocketConnector` default (60ms poll slice over the shared bounded
  blocking WebSocket transport in `streaming_ws.rs`). Config parsing adds
  `tts.streaming.{min_len,provider}`, `tts.openai.{consent_attestation,language,pcm_sample_rate}`,
  `tts.elevenlabs.streaming_model_id` and `tts.xai.{optimize_streaming_latency,sample_rate,
  bit_rate,text_normalization,streaming_url}`; OpenAI/xAI sync bodies forward the new extras.
- **Dashboard speech pickers + DeepInfra live voice-config rows** (`speech_schema.rs`,
  `audio_admin.rs`): `/api/config/schema` now exposes select options for `tts.provider` and
  `stt.provider` (built-in rows plus command-type providers from `tts.providers`/`stt.providers`,
  enabled media plugin manifests and the active provider) and static `stt.*.model` /
  `stt.openai.streaming_model` catalogs matching the upstream dashboard schema. `voice-config`
  queries the shared `deepinfra_catalog` for active DeepInfra STT/TTS selections (honoring
  `DEEPINFRA_BASE_URL`), resolves an unpinned model to the first live catalog id like upstream
  `_deepinfra_model`, and returns `models` picker rows (pinned/configured model first, then live
  ids, deduped) for client-direct speech surfaces; tests cover live rows, pinned selection and
  schema merges.
- **Plugin PCM streaming TTS adaptation** (`media_providers.rs`, `plugins/media_bridge.rs`,
  `plugins/worker_entry.py`, `speech_tts_streaming.rs`, `audio_admin.rs`): `TtsProvider` gained
  `streams_pcm` / `stream_sample_rate` / `stream_pcm`; the plugin bridge reads the descriptor
  attributes, validates a finite rate >= 1 Hz, invokes the worker `stream` method, and the worker
  materializes yielded byte iterables into bounded base64 chunks (16 MiB cap). The streamer
  registry resolves `PluginPcmStreamer` under the upstream pin/auto/configured-provider rules
  (never replacing a built-in or same-named command provider, invalid/missing rate falls back to
  per-sentence synthesis) through `resolve_plugin_streaming_provider`,
  `stream_plugin_sentence` and `stream_sentence_with_registry`; dashboard
  `DefaultAudioRuntime` now consults an injectable media provider registry before the sync
  fallback. Tests cover the plugin worker bridge, cap/fallback rules and dashboard runtime.
- **Tests**: loopback/sequence/fake-provider/fixture tests in
  `crates/tools/tests/media_tools.rs` (40 tests covering built-in OpenRouter/xAI/DeepInfra/Meta
  image wires and local result caching, Krea URL caching, transcription command normalize/.silk/
  container-retry/oversize segmentation seams, cloud silence-trim routing/opt-out, DeepInfra
  live STT/TTS catalog selection, managed audio gateway 429 retry with an injected
  sleeper, TTS container repair/Opus conversion/chunk combining/delivery packing with injected
  processors and a fake runner for the default ffmpeg command, xAI video storage options and
  response extras, native vision attach embed-budget downscale/repeat refusal/duplicate-turn
  refusal/failed-embed release, plus native vision shapes, crop/scale notes,
  video metadata/frames, registry/plugin discovery/fake dispatch, managed FAL retry/billing/4xx
  and strict selection, managed Krea submit/poll/FAL fallback, local TTS/STT runtime commands
  and xAI tag rewrite fallback, xAI video edit/extend shapes/validation, dynamic provider
  schema/budget, command/Edge/local speech, Mistral and DeepInfra wires, managed OpenAI audio,
  inline budget downscale, FAL/xAI output download, DeepInfra video catalog/submit/poll/URL +
  content downloads/job failure, video output retry/cache hit/refresh/URL fallback with injected
  sleeper, injected-sleeper vision download retry and cross-kind rejection, vision temperature on
  all wire shapes, vision image converter crop/native-attach downscale and OpenRouter
  live-catalog clamping/cache/cost), plus module tests in `image_codec.rs`, `media.rs`,
  `vision_analyze.rs`, `vision_history.rs`, `video_generate.rs`,
  `media_providers.rs`, `speech_audio.rs`, `speech_streaming.rs`, `speech_text.rs`,
  `speech_tts_streaming.rs`, `deepinfra_catalog.rs`,
  `video_output.rs`, `speech_command.rs`, `speech_delivery.rs`, `speech_local.rs`,
  `speech_tags.rs`, `video_xai.rs`,
  `video_probe.rs`, `command_runner.rs`, `crates/config/src/media.rs`, `crates/cli/src/tools_cmd.rs`,
  `speech_schema.rs`, `inbound_transcription.rs` and `post_setup.rs`.
- **Bundled WebSocket transport + managed streaming route + dashboard audio runtime**
  (`streaming_ws.rs`, `speech_tts_streaming.rs`, `speech_streaming.rs`, `audio_admin.rs`):
  `BlockingWebSocket` runs each `tokio-tungstenite` connection on an owned worker thread with
  bounded inbound/outbound queues, handshake/close timeouts, 16 MiB message ceilings, ping
  replies and explicit terminal errors; `TungsteniteStreamingTtsWebSocketConnector` and
  `TungsteniteStreamingConnector` adapt it to the injectable xAI streaming TTS and live STT
  seams (loopback tests cover both wires). Streaming TTS resolves explicit managed `nous`
  selections through `resolve_openai_audio_gateway` with an injectable `ManagedGateway`
  (`resolve_streaming_provider_with_gateway`, `openai_streaming_request_with_gateway`,
  `stream_openai_sentence_with_gateway`, `stream_sentence_with_gateway`,
  `streaming_available_with_gateway`), routing to `{gateway_origin}/v1/audio/speech` with the
  gateway user token, ignoring direct keys and coercing unsupported models to
  `gpt-4o-mini-tts` unless `tts.openai.base_url` is pinned. The dashboard
  `DefaultAudioRuntime` now tries streaming TTS (OpenAI/Gemini/ElevenLabs/xAI + managed `nous`)
  before falling back to sync TTS, decodes WAV through the Rust fast path and non-WAV/stereo
  audio through an injectable `SpeakAudioDecoder` / `SpeakAudioDecodeRunner`
  (`DefaultSpeakAudioDecoder` with the production `FfmpegSpeakDecodeRunner` `ffmpeg` pipe
  command, 60s timeout, 64 MiB cap), and opens live STT sessions through
  `speech_streaming::open_streaming_session` with input-rate resampling, partial forwarding
  and off-runtime finalize. `voice-config` now reports the real `streaming_available` probe,
  resolves managed `nous` TTS/STT through the gateway, includes the sorted Whisper
  hallucination phrase list and forwards `tts.openai` `language`/`consent_attestation` in
  `extra_body`.

## Remaining gaps

- **Plugin execution**: plugin manifests are discovered for provider availability/diagnostics, but
  there is no in-process Python plugin runtime for media providers; real third-party providers
  must register a Rust trait implementation through `MediaProviderRegistry`. Bundled Python
  plugins are not executed through the plugin host.
- **Managed gateway account checks**: `EnvManagedGateway` uses an explicit
  `TOOL_GATEWAY_USER_TOKEN` and vendor URL environment; Nous Portal OAuth token refresh,
  account entitlement probes and free-tier guest rules are not ported. Portal image gateway
  wire bodies and the OpenAI Codex OAuth image route are absent. The built-in Krea provider
  covers the direct/managed job flow and FAL fallback (and caches result URLs), but the pinned
  upstream Krea plugin has no live model metadata endpoint, so model metadata remains the curated
  table; managed audio 429 retry does not refresh OAuth tokens or retry `Retry-After` values over
  the 30s cap.
- **Image generation**: catalog remains a curated subset rather than every upstream FAL model;
  the built-in OpenRouter/xAI/DeepInfra/Meta providers use synchronous static `list_models`
  snapshots (live catalogs are fetched during async generation, not for schema/picker listing)
  and OpenRouter live `/models` chat-catalog rows are not merged into `list_models`; built-in
  codec cannot decode/resize JPEG/WebP/HEIC/AVIF/GIF/SVG, so those sources pass through or fail
  with a convert hint for crop/downscale; PNG-only re-encoding can be larger than JPEG for
  photos; OpenAI image editing still uses repeated multipart `image` parts rather than the SDK's
  array shape.
- **Vision/video analysis**: `auxiliary.vision.max_tokens` is forwarded on all three wire shapes,
  but the auxiliary client's `fallback_chain`, transient retry/backoff ladder and OAuth refresh
  rungs are not wired into this tool's native wire implementation. History embed budgets,
  repeat-image caps and active-turn duplicate refusal are ported for the native multimodal
  attach path; embed-budget downscaling still depends on the built-in PNG/BMP codec or an
  injected `VisionImageConverter` (no bundled JPEG/WebP/HEIC/AVIF decoder/rasterizer ships in
  this build), and computer-use screenshot shrinking is not wired. Region crop/downscale works
  for PNG/BMP plus converted formats when a converter is injected. Anthropic is sent the
  Messages wire shape with image/video blocks (the real Anthropic API does not accept video
  frames; providers supporting Anthropic-compatible video may); Gemini native base
  normalization is limited to a version-segment check (no Vertex Express `/publishers/google`
  completion). Video frame extraction requires an `ffmpeg` binary or an injected runner, uses
  approximate evenly-spaced timestamps from parsed container duration, and is not wired to
  provider-specific frame modes.
- **TTS**: Edge uses the command seam (`tts.edge.command` / `edge-tts` CLI) rather than a
  pure-Rust Edge WebSocket client; local NeuTTS/KittenTTS/Piper Python runtimes are not bundled
  (they run through the configured runtime command seam, with no automatic package installs or
  model caches); xAI/Gemini tag rewrites have seams + deterministic fallbacks; delivery/Opus
  conversion defaults to an `ffmpeg` command (no bundled encoder), and command/plugin voice
  opt-in conversions skip conversion on non-Opus platforms to preserve the legacy single-file
  delivery contract. Streaming TTS provider wires and sentence chunking/interruption seams are
  ported with a bundled `tokio-tungstenite` WebSocket client for xAI and an explicit managed
  `nous` streaming route through the `openai-audio` gateway (model coercion + injectable
  gateway seam); the default dashboard `speak-stream` runtime now prefers streaming TTS and
  falls back to sync TTS with WAV decoding or the injectable `ffmpeg` decode runner (the
  binary itself is not bundled, so hosts without `ffmpeg` still answer `fallback` for non-WAV
  providers). Plugin-declared PCM streaming providers are adapted through the
  `TtsProvider::streams_pcm`/`stream_sample_rate`/`stream_pcm` seam and
  `stream_sentence_with_registry`, with the Python plugin worker materializing the byte
  generator into bounded base64 chunks (not incremental frames) and the dashboard default
  runtime using an injectable (empty by default) `MediaProviderRegistry` until hosts register
  plugin providers; plugin streaming reads only top-level `tts.speed` (no top-level voice/model
  picker fields in `TtsConfig`).
- **Transcription**: faster-whisper local engine (Python runtime not bundled; `stt.local.command`
  provides the local runtime seam) and `pilk`-bundled `.silk` decoding (only the env-command seam
  is wired) remain unported. CAF voice notes convert to WAV before remote/command/plugin uploads
  (`ffmpeg` then `afconvert`, local providers skip) and local commands normalize non-WAV/AIFF
  inputs through `ffmpeg`; gateway inbound voice notes are auto-transcribed through the injectable
  `VoiceTranscriber` seam with content dedupe, transcript/empty/failure/disabled notes,
  `stt.enabled` / `stt.echo_transcripts` gates and the `🎙️ "..."` echo (no busy-follow-up
  handoff/pending-echo caching beyond the turn path). Streaming transcription provider wire
  state machines/resampler and injectable `StreamingConnector`/`StreamingConnection` seams are
  ported with the bundled `TungsteniteStreamingConnector`, and the dashboard default runtime
  opens live STT sessions for built-in wires when `stt.streaming` is enabled (partial forwarding,
  input-rate resampling and off-runtime finalize); plugin streaming sessions are not adapted and
  `voice-config` resolves DeepInfra STT/TTS models from the live catalog with `models` picker rows
  (still no live DeepInfra rows in the static `/api/config/schema` selects).
  Cloud silence trimming and silence-aware segment cuts are ported; DeepInfra STT/TTS model
  catalogs query the live `stt`/`tts` tags (list surfaces still resolve synchronously at call
  time rather than pre-listing picker rows).
- **Video generation**: FAL families and OpenRouter live catalog/capability clamping remain a
  curated subset; xAI reference-image model validation remains simplified (storage options and
  public/temporary URL response extras are wired through the shared `video_gen.xai.storage`
  config); edit/extend use `grok-imagine-video` and do not wire xAI OAuth credential pooling;
  DeepInfra video is now a built-in provider backed by the live `video-gen` catalog (no static
  picker snapshot); local output download retries through the injectable downloader seam and
  caches/refreshes by URL fingerprint, while OpenRouter video content downloads still do not
  reuse pooled credential rotation.
- **CLI configuration UI**: provider/voice/model pickers and local speech runtime installs remain
  unported; post-setup hooks for local Python speech runtimes stay honest "not available" stubs.
  The dashboard `voice-config` route now resolves managed `nous` TTS/STT routes, reports live
  streaming availability and forwards the hallucination filter / `extra_body` fields, but
  interactive provider/voice pickers and local runtime installation flows are still absent.
