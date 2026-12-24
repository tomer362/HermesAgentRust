# Media and speech tools — parity scope and remaining gaps

Upstream sources at pinned `403e21026342e4fb5856fee10926213e10b9e678`:
`tools/image_generation_tool.py`, `tools/image_generation_catalog.py`,
`tools/image_generation_managed.py`, `tools/image_source.py`,
`tools/vision_tools.py`, `tools/vision_tools_image_prep.py`,
`tools/vision_tools_history_budget.py`, `tools/video_generation_tool.py`,
`agent/video_gen_provider.py`, `tools/tts_tool.py`, `tools/tts_elevenlabs_voices.py`,
`speech/synthesis/*`, `speech/transcription/*`, `tools/toolsets.py`,
`hermes_cli/config_defaults.py` and the bundled `plugins/image_gen/*` and
`plugins/video_gen/*` providers.

This branch adds a bounded model-facing media/speech slice with real request/response parsers and
injectable REST endpoints (profile config `*.base_url`, legacy environment overrides and loopback
fake servers in tests).

## Implemented

- **Config parsing** (`crates/config/src/media.rs`): `image_gen`, `video_gen`, `tts`, `stt`,
  `auxiliary.vision`, `vision.embed_target_bytes` and `security.allow_private_urls`, with upstream
  defaults and permissive fallback for wrong-typed values.
- **Shared media policy** (`crates/tools/src/media.rs`): `data:`, `http(s):`, `file://` and local
  path resolution; magic-byte image sniffing and video container sniffing; support-extension
  validation; 50 MiB ingest / 25 MiB audio upload caps; credential-read guard (including symlink
  resolution, `.env`, `auth.json`, `.ssh`/`.aws`/`.gnupg`/`.kube`/`.docker`/`.azure`, `mcp-tokens`
  and Hermes OAuth stores); SSRF private-address blocking with `HERMES_ALLOW_PRIVATE_URLS` /
  `security.allow_private_urls` override and redirect re-validation; bounded response bodies;
  redaction of model-facing errors/results; TTS output-path guard rejecting `MEDIA:` directives,
  control characters, `..` traversal and protected credential/system paths.
- **Tools and toolsets** (`registry.rs`, `dispatcher.rs`):
  `vision_analyze` (`vision`, read-only), `video_analyze` (`video`, read-only),
  `image_generate` (`image_gen`, external checkpoint, own policy), `video_generate`
  (`video_gen`, external checkpoint, own policy), `text_to_speech` (`tts`, workspace-write
  effect owned policy) and `transcribe_audio` (`stt`, read-only, aliases `transcription` /
  `transcribe`). Registry aliases resolve in dispatch; tools are credential/config-gated and
  existing toolsets/defaults are preserved.
- **`image_generate`**: FAL.ai catalog subset (FLUX 2 Klein/Pro, Z-Image Turbo, Nano Banana
  Pro/2, GPT Image 1.5/2/2.5/2.6 tiers) with size-style families, supports/edit whitelists,
  queue submit + status/response polling, per-call opt-in Clarity upscale, and local/data source
  inlining with budget check; OpenAI `/images/generations` and multipart `/images/edits` with
  GPT-Image-2 tier mapping, custom-model passthrough, base64 image caching and URL fallback.
- **`vision_analyze` / `video_analyze`**: local/URL/data-URL file validation, base64 data-URL
  media messages (`image_url` / `video_url` content parts), OpenAI-compatible `/chat/completions`
  requests with auth/model config and one empty-content retry, reasoning/content extraction,
  upstream error classification hints and size limits (20 MB image / 50 MB video base64).
- **`text_to_speech`**: deterministic spoken-text cleanup, provider-cap chunk splitting,
  OpenAI `/audio/speech` (instructions/speed and opus→mp3 format fallback), ElevenLabs audio and
  paginated `find_voices` (library/account), xAI `/tts`, Gemini `generateContent` PCM→WAV, and
  MiniMax `t2a_v2` hex audio; atomic output writes so failures preserve existing files.
- **`transcribe_audio`**: local audio path validation (credential guard, symlink refusal, supported
  formats, 25 MB cap, empty/oversize errors), OpenAI/Groq/DeepInfra/Mistral multipart
  `/audio/transcriptions`, xAI `/stt` multipart, ElevenLabs `/speech-to-text` multipart,
  response text/JSON/Voxtral-prefix normalization, bounded retries and connection/timeout/API
  error envelopes.
- **`video_generate`**: FAL family routing subset (Pixverse v6, LTX 2.3/2.5, Seedance 2.0/Mini,
  Veo 3.1, Wan 3.0, Kling 3.0, MiniMax H3 Max) with duration enum/clamp, resolution/aspect
  filtering, duration string/int styles, image-to-video endpoint routing, queue polling and
  optional SeedVR upscale; xAI `/videos/generations` + `/videos/{id}` polling; OpenRouter
  `/videos` submit/poll/content download to the profile video cache. Dynamic schema is
  capability-gated from the configured provider/family.
- **Tests**: loopback fake-server and unit tests in `crates/tools/tests/media_tools.rs`,
  `crates/config/src/media.rs`, and module tests for image/video/vision/speech helpers.

## Remaining gaps

- **Managed Nous Tool Gateways / plugin registries**: `nous` managed FAL/Krea/Portal routing,
  Krea-specific controls, OpenAI Codex OAuth image route, plugin discovery for third-party
  image/video/TTS/STT providers, command-type TTS/STT providers, and managed gateway
  retry/billing error translation are not ported.
- **Image generation**: catalog is a curated subset (not every upstream FAL model); inline source
  downscaling to fit the 3.5 MB gateway budget is not implemented (over-budget sources error);
  OpenRouter/xAI/DeepInfra/Meta image provider plugins are absent; OpenAI image editing uses
  repeated multipart `image` parts rather than the SDK's array shape.
- **Vision/video analysis**: native multimodal tool-result attach fast path, image downscaling /
  re-encode / region crop, history embed budgets and duplicate-image refusal are not ported;
  Anthropic/Gemini native request shapes and provider-specific auxiliary routing fall back to
  OpenAI-compatible chat completions. `region` is validated but not cropped (full image is sent).
- **Video analysis**: no frame sampling/metadata extraction beyond MIME/size; only the bounded
  provider data-URL path is implemented. `region` and large-file transcoding are absent.
- **TTS**: Edge (default), local NeuTTS/KittenTTS/Piper, Mistral Voxtral, DeepInfra, Gemini
  persona prompt/audio tags, xAI auto speech tags, delivery packing/platform Opus conversion,
  OGG container repair and command/plugin providers are not ported. Chunked output stays as
  separate `chunkNNN` files (no combine step).
- **Transcription**: local faster-whisper / local command engines, `.silk` conversion, ffmpeg
  silence trimming/transcoding container retry, streaming transcription, gateway voice-note
  integration and plugin/command providers are not ported. Wire audio files >25 MB are refused
  instead of chunked. Cloud trimming/format-retry behavior differs from upstream.
- **Video generation**: FAL families and OpenRouter live catalog/capability clamping are reduced
  to a curated subset; OpenRouter model catalog endpoint and exact per-model enum clamping are
  not queried; xAI reference-image model validation and storage-options flows are simplified;
  `xai_video_edit` / `xai_video_extend` tools, local file output download for FAL/xAI,
  DeepInfra video provider and `video_gen` provider plugin registry are not ported.
- **Toolsets/defaults and CLI**: media toolsets are registered and selectable/enumerable, but the
  interactive CLI default toolset list was left unchanged to preserve existing tool-snapshot
  behavior; upstream's `hermes-cli` core includes `vision_analyze`, `image_generate` and
  `text_to_speech` by default when configured. `hermes tools` labels are updated and the
  numbered interactive picker writes provider selection + env keys for the port-supported
  media providers, but provider/voice/model pickers and local speech runtime installs remain
  unported (see `docs/parity/TOOLS_CONFIG_UI_PARITY.md`).
