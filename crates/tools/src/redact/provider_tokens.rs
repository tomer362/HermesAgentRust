use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

// Contiguous token shapes from the pinned agent/redact.py prefix table.
pub(crate) static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"sk-[A-Za-z0-9_-](?:\.?[A-Za-z0-9_-]){9,}|",
        r"ctx7sk-[A-Za-z0-9_-]{10,}|",
        r"gh[pousr]_[A-Za-z0-9]{10,}|github_pat_[A-Za-z0-9_]{10,}|",
        r"xapp-\d+-[A-Za-z0-9-]{10,}|xox[baprs]-[A-Za-z0-9-]{10,}|",
        r"AIza[A-Za-z0-9_-]{30,}|GOCSPX-[A-Za-z0-9_-]{8,}|",
        r"ya29\.(?:[a-z]\.)?[A-Za-z0-9_-]{20,}|AQ\.[A-Za-z0-9_-]{40,}|1//0[A-Za-z0-9_-]{20,}|",
        r"pplx-[A-Za-z0-9]{10,}|fal_[A-Za-z0-9_-]{10,}|fc-[A-Za-z0-9]{10,}|",
        r"bb_live_[A-Za-z0-9_-]{10,}|gAAAA[A-Za-z0-9_=-]{20,}|AKIA[A-Z0-9]{16}|",
        r"sk_live_[A-Za-z0-9]{10,}|sk_test_[A-Za-z0-9]{10,}|rk_live_[A-Za-z0-9]{10,}|",
        r"hf_[A-Za-z0-9]{10,}|r8_[A-Za-z0-9]{10,}|npm_[A-Za-z0-9]{10,}|pypi-[A-Za-z0-9_-]{10,}|",
        r"dop_v1_[A-Za-z0-9]{10,}|doo_v1_[A-Za-z0-9]{10,}|am_(?:org_)?[A-Za-z0-9]{20,}|",
        r"sk_[A-Za-z0-9_]{10,}|tvly-(?:[A-Za-z0-9]{1,8}-){0,3}[A-Za-z0-9]{10,}|",
        r"exa_[A-Za-z0-9]{10,}|gsk_[A-Za-z0-9]{10,}|syt_[A-Za-z0-9]{10,}|",
        r"retaindb_[A-Za-z0-9]{10,}|hsk-[A-Za-z0-9]{10,}|mem0_[A-Za-z0-9]{10,}|brv_[A-Za-z0-9]{10,}|",
        r"xai-[A-Za-z0-9]{30,}|ntn_[A-Za-z0-9]{10,}|fw[-_][A-Za-z0-9]{30,}|fpk_[A-Za-z0-9]{30,}|",
        r"SG\.(?:[A-Za-z0-9_-]{22,}\.[A-Za-z0-9_-]{10,}|[A-Za-z0-9_-]{22,})|",
        r"(?:glpat|gloas|gldt|glcbt|glptt|glft|glimt|glagent|glsoat|glffct|glwt)-[A-Za-z0-9_-]{10,}|",
        r"glrtr?-[A-Za-z0-9_.-]{10,}|GR1348941[A-Za-z0-9_-]{10,}|",
        r"glsa_[A-Za-z0-9]{10,}(?:_[A-Fa-f0-9]{8})?|glc_eyJ[A-Za-z0-9+/]{29,}={0,3}|pk-lf-[A-Za-z0-9-]{8,}"
    )).expect("provider token regex")
});

const LABELS: &[&str] = &[
    "sk-",
    "ctx7sk-",
    "ghp_",
    "github_pat_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "xapp-",
    "xox",
    "AIza",
    "GOCSPX-",
    "ya29",
    "AQ",
    "1//0",
    "pplx-",
    "fal_",
    "fc-",
    "bb_live_",
    "gAAAA",
    "AKIA",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "hf_",
    "r8_",
    "npm_",
    "pypi-",
    "dop_v1_",
    "doo_v1_",
    "am_",
    "sk_",
    "tvly-",
    "exa_",
    "gsk_",
    "syt_",
    "retaindb_",
    "hsk-",
    "mem0_",
    "brv_",
    "xai-",
    "ntn_",
    "fw-",
    "fw_",
    "fpk_",
    "SG.",
    "glpat-",
    "gloas-",
    "gldt-",
    "glrt-",
    "glrtr-",
    "glcbt-",
    "glptt-",
    "glft-",
    "glimt-",
    "glagent-",
    "glsoat-",
    "glffct-",
    "glwt-",
    "GR1348941",
    "glsa_",
    "glc_eyJ",
    "pk-lf-",
];

/// Redact a prefix-matched credential to a non-reusable sentinel: no head/tail
/// characters, only the vendor prefix label so the credential kind stays visible.
pub(crate) fn nonreusable(token: &str) -> String {
    if token.is_empty() {
        return "«redacted-secret»".to_owned();
    }
    match LABELS.iter().find(|label| token.starts_with(**label)) {
        Some(label) => format!("«redacted:{label}…»"),
        None => "«redacted-secret»".to_owned(),
    }
}

/// Cheap pre-screen derived from the prefix table: every built-in prefix match contains one
/// of these literal labels. Keeps the control-split scan off secret-free text.
pub(crate) fn has_known_prefix_substring(text: &str) -> bool {
    LABELS.iter().any(|label| text.contains(label))
}

/// Upstream `_is_glued_identifier`: a token glued to an identifier by `-`/`_` whose body is
/// not opaque (ordinary project and config names survive).
pub(crate) fn is_glued_identifier(token: &str, previous: Option<char>) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    if !matches!(previous, '-' | '_') {
        return false;
    }
    !(token.starts_with("GOCSPX-")
        || token.starts_with("ya29.")
        || token.starts_with("1//0")
        || opaque(token))
}

pub fn mask(line: &str) -> Cow<'_, str> {
    if has_known_prefix_substring(line)
        && let Some(redacted) = super::control_split::mask_control_split_tokens(line)
    {
        let owned = redacted.into_owned();
        let contiguous = mask_contiguous(&owned);
        return match contiguous {
            Cow::Owned(value) => Cow::Owned(value),
            Cow::Borrowed(_) => Cow::Owned(owned),
        };
    }
    mask_contiguous(line)
}

fn is_sg_code_lookalike(token: &str, next: Option<u8>) -> bool {
    let Some(body) = token.strip_prefix("SG.") else {
        return false;
    };
    // Three-part keys always mask; only a bare key id is checked against code shapes
    // (``SG.rebound_binding_fields(``, snake_case/UPPER_SNAKE identifiers).
    if body.contains('.') {
        return false;
    }
    if next == Some(b'(') {
        return true;
    }
    let all_lower = body
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    let all_upper = body
        .bytes()
        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
    all_lower || all_upper
}

fn mask_contiguous(line: &str) -> Cow<'_, str> {
    let bytes = line.as_bytes();
    let mut output = None::<String>;
    let mut written = 0;
    for found in TOKEN.find_iter(line) {
        let token = found.as_str();
        let left = found
            .start()
            .checked_sub(1)
            .and_then(|index| bytes.get(index));
        if left.is_some_and(u8::is_ascii_alphanumeric)
            || bytes
                .get(found.end())
                .is_some_and(u8::is_ascii_alphanumeric)
            || is_sg_code_lookalike(token, bytes.get(found.end()).copied())
            || matches!(left, Some(b'-' | b'_'))
                && !["GOCSPX-", "ya29.", "1//0"]
                    .iter()
                    .any(|prefix| token.starts_with(prefix))
                && !opaque(token)
        {
            continue;
        }
        let output = output.get_or_insert_with(|| String::with_capacity(line.len()));
        output.push_str(&line[written..found.start()]);
        if let Some(label) = LABELS.iter().find(|label| token.starts_with(**label)) {
            output.push_str("«redacted:");
            output.push_str(label);
            output.push_str("…»");
        } else {
            output.push_str("«redacted-secret»");
        }
        written = found.end();
    }
    if let Some(mut output) = output {
        output.push_str(&line[written..]);
        Cow::Owned(output)
    } else {
        Cow::Borrowed(line)
    }
}

fn opaque(token: &str) -> bool {
    token
        .split(|character: char| !character.is_ascii_alphanumeric())
        .any(|run| {
            run.len() >= 16
                && !run.bytes().all(|byte| byte.is_ascii_lowercase())
                && !run.bytes().all(|byte| byte.is_ascii_uppercase())
                && !run.bytes().all(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::mask;

    #[test]
    fn masks_provider_shapes_without_rewriting_glued_identifiers() {
        let github = format!("ghp_{}", "Ab1c".repeat(5));
        let openai = format!("sk-{}", "De2f".repeat(6));
        let slack = format!("xoxb-{}", "Gh3i".repeat(4));
        let input = format!("{github}-{openai} {slack} build-sk-not-for-production");
        assert_eq!(
            mask(&input),
            "«redacted:ghp_…»-«redacted:sk-…» «redacted:xox…» build-sk-not-for-production"
        );
        assert_eq!(mask("taskscikit-learn").as_ref(), "taskscikit-learn");
    }
}
