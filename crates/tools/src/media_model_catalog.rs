//! Selectable model catalogs for the built-in image/video generation backends.
//!
//! Mirrors the picker rows produced by upstream `plugins/image_gen/*` and `plugins/video_gen/*`
//! (`list_models()` / `default_model()`) for the backends this native port implements, so the
//! dashboard `/api/tools/toolsets/{name}/models` and `PUT .../model` routes expose the same
//! id/display/speed/strengths/price row shape and validated defaults.

use serde_json::{Value, json};

type Row = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

const IMAGE_FAL: [Row; 11] = [
    (
        "fal-ai/flux-2/klein/9b",
        "FLUX 2 Klein 9B",
        "<1s",
        "Fast, crisp text",
        "$0.006/MP",
    ),
    (
        "fal-ai/flux-2-pro",
        "FLUX 2 Pro",
        "~6s",
        "Studio photorealism",
        "$0.03/MP",
    ),
    (
        "fal-ai/z-image/turbo",
        "Z-Image Turbo",
        "~2s",
        "Bilingual EN/CN, 6B",
        "$0.005/MP",
    ),
    (
        "fal-ai/nano-banana-pro",
        "Nano Banana Pro (Gemini 3 Pro Image)",
        "~8s",
        "Gemini 3 Pro, reasoning depth, text rendering",
        "$0.15/image (1K)",
    ),
    (
        "fal-ai/nano-banana-2",
        "Nano Banana 2 (Gemini 3.1 Flash Image)",
        "~3s",
        "Fast reasoning, multilingual text, infographics",
        "Lower-cost Flash tier",
    ),
    (
        "fal-ai/gpt-image-1.5",
        "GPT Image 1.5",
        "~15s",
        "Prompt adherence",
        "$0.034/image",
    ),
    (
        "fal-ai/gpt-image-2",
        "GPT Image 2",
        "~20s",
        "SOTA text rendering + CJK, world-aware photorealism",
        "$0.04-0.06/image",
    ),
    (
        "openai/gpt-image-2.5/flare/text-to-image",
        "GPT Image 2.5 Flare",
        "Fast",
        "Everyday image generation and editing",
        "",
    ),
    (
        "openai/gpt-image-2.5/sunburst/text-to-image",
        "GPT Image 2.5 Sunburst",
        "Slower",
        "Precision generation and editing",
        "",
    ),
    (
        "openai/gpt-image-2.6/flare/text-to-image",
        "GPT Image 2.6 Flare",
        "Fast",
        "Latest everyday image generation and editing",
        "",
    ),
    (
        "openai/gpt-image-2.6/sunburst/text-to-image",
        "GPT Image 2.6 Sunburst",
        "Slower",
        "Latest precision generation and editing",
        "",
    ),
];

const IMAGE_OPENAI: [Row; 3] = [
    (
        "gpt-image-2-low",
        "GPT Image 2 (Low)",
        "~15s",
        "Fast iteration, lowest cost",
        "",
    ),
    (
        "gpt-image-2-medium",
        "GPT Image 2 (Medium)",
        "~40s",
        "Balanced - default",
        "",
    ),
    (
        "gpt-image-2-high",
        "GPT Image 2 (High)",
        "~2min",
        "Highest fidelity, strongest prompt adherence",
        "",
    ),
];

const IMAGE_KREA: [Row; 4] = [
    (
        "krea-3",
        "Krea 3",
        "~5s (1K) / ~40s (2K, high thinking)",
        "Generates and edits existing images from instructions; keeps products, characters, logos and text consistent.",
        "$0.03 (1K) / $0.06 (2K), +$0.02 (1K) or $0.07 (2K) per reference image, +$0.02 high thinking",
    ),
    (
        "krea-2-medium",
        "Krea 2 Medium",
        "~15-25s",
        "Illustration, anime, painting, expressive styles. Faster + cheaper.",
        "$0.030 (text) / $0.035 (style refs) / $0.040 (moodboards)",
    ),
    (
        "krea-2-large",
        "Krea 2 Large",
        "~25-60s",
        "Photorealism, raw textured looks (motion blur, grain), expressive styles.",
        "$0.060 (text) / $0.065 (style refs) / $0.070 (moodboards)",
    ),
    (
        "krea-2-medium-turbo",
        "Krea 2 Medium Turbo",
        "~8-15s",
        "Fastest Krea 2 - medium quality at lower latency / cost.",
        "$0.015 (text) / $0.0175 (style refs)",
    ),
];

const VIDEO_FAL: [Row; 9] = [
    (
        "ltx-2.3",
        "LTX 2.3 (22B)",
        "~30-60s",
        "22B model with native audio generation. Affordable.",
        "",
    ),
    (
        "ltx-2.5",
        "LTX 2.5",
        "~30-90s",
        "Lightricks open-source audio-video model. Native audio, up to 20s / 4K (i2v), camera-motion presets.",
        "",
    ),
    (
        "pixverse-v6",
        "Pixverse v6",
        "~30-90s",
        "Affordable. Negative prompts. 1-15s durations.",
        "",
    ),
    (
        "seedance-2.0-mini",
        "Seedance 2.0 Mini",
        "~30-90s",
        "ByteDance. Faster/cheaper Seedance tier, audio + lip-sync, 4-15s.",
        "",
    ),
    (
        "veo3.1",
        "Veo 3.1",
        "~60-120s",
        "Google DeepMind. Cinematic, native audio, strong prompt adherence.",
        "",
    ),
    (
        "seedance-2.0",
        "Seedance 2.0",
        "~60-120s",
        "ByteDance. Cinematic, synchronized audio + lip-sync, 4-15s.",
        "",
    ),
    (
        "wan-3.0",
        "Wan 3.0",
        "~60-180s",
        "Alibaba latest gen. 2-30s clips, native audio, up to 1080p, lip-sync.",
        "",
    ),
    (
        "kling-v3",
        "Kling 3.0 (Standard)",
        "~60-180s",
        "Kuaishou frontier core model. Cinematic motion, native audio, 3-15s.",
        "",
    ),
    (
        "minimax-h3-max",
        "MiniMax H3 Max (fal post-train)",
        "~5-30s",
        "fal's post-trained MiniMax H3. Top-ranked quality/prompt adherence/aesthetics, 768p in seconds, 5-15s.",
        "",
    ),
];

const VIDEO_XAI: [Row; 2] = [
    (
        "grok-imagine-video",
        "Grok Imagine Video",
        "~60-240s",
        "Text-to-video; legacy image-to-video fallback.",
        "see https://docs.x.ai/developers/models/grok-imagine-video",
    ),
    (
        "grok-imagine-video-1.5",
        "Grok Imagine Video 1.5",
        "~60-240s",
        "Latest xAI image-to-video model.",
        "see https://docs.x.ai/developers/pricing",
    ),
];

const VIDEO_OPENROUTER: [Row; 1] = [(
    "minimax/hailuo-3-max",
    "MiniMax: Hailuo 3 Max",
    "",
    "5-15s, 480p/768p, i2v",
    "",
)];

fn rows(table: &[Row]) -> Vec<Value> {
    table
        .iter()
        .map(|(id, display, speed, strengths, price)| {
            json!({
                "id": id,
                "display": display,
                "speed": speed,
                "strengths": strengths,
                "price": price,
            })
        })
        .collect()
}

/// `(models, default_model)` for one built-in image/video backend plugin, or `None` when the
/// toolset has no model catalog or the provider name is not one of the built-in plugins.
pub fn model_catalog(toolset: &str, plugin: &str) -> Option<(Vec<Value>, String)> {
    let plugin = plugin.trim().to_ascii_lowercase();
    match (toolset, plugin.as_str()) {
        ("image_gen", "fal") => Some((rows(&IMAGE_FAL), "fal-ai/flux-2/klein/9b".to_owned())),
        ("image_gen", "openai") => Some((rows(&IMAGE_OPENAI), "gpt-image-2-medium".to_owned())),
        ("image_gen", "krea") => Some((rows(&IMAGE_KREA), "krea-2-medium".to_owned())),
        ("video_gen", "fal") => Some((rows(&VIDEO_FAL), "pixverse-v6".to_owned())),
        ("video_gen", "xai") => Some((rows(&VIDEO_XAI), "grok-imagine-video".to_owned())),
        ("video_gen", "openrouter") => {
            Some((rows(&VIDEO_OPENROUTER), "minimax/hailuo-3-max".to_owned()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_rows_include_defaults_and_reject_unknown_backends() {
        let (models, default) = model_catalog("image_gen", "fal").unwrap();
        assert_eq!(models.len(), 11);
        assert!(models.iter().any(|row| row["id"] == default));
        assert_eq!(default, "fal-ai/flux-2/klein/9b");
        let (models, default) = model_catalog("video_gen", "xai").unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(default, "grok-imagine-video");
        assert!(model_catalog("video_gen", "unknown").is_none());
        assert!(model_catalog("web", "fal").is_none());
    }
}
