//! Credential reference values (`agent/redact_headers.py`): a header/flag value that only
//! names where the credential lives (shell/env references, `$(secret-reader ...)`
//! substitutions, Helm/Jinja template paths, docs placeholders) is not masked.

use std::sync::LazyLock;

use regex::Regex;

const NAME_PATH: &str = r"[A-Za-z_$][A-Za-z0-9_$]*(?:\.[A-Za-z_$][A-Za-z0-9_$]*)*";

const SECRET_READ_OPERATIONS: &[&str] = &[
    "cat",
    "printenv",
    "op read",
    "op item get",
    "pass show",
    "gopass show",
    "gcloud secrets versions access",
    "gcloud auth print-access-token",
    "gcloud auth print-identity-token",
    "gcloud auth application-default print-access-token",
    "gh auth token",
    "vault kv get",
    "vault read",
    "vault print token",
    "security find-generic-password",
    "security find-internet-password",
    "secret-tool lookup",
];

fn escape_reader_operation(operation: &str) -> String {
    operation
        .split(' ')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(r"[ \t]+")
}

fn reference_pattern(anchored: bool) -> Regex {
    let readers = SECRET_READ_OPERATIONS
        .iter()
        .map(|operation| escape_reader_operation(operation))
        .collect::<Vec<_>>()
        .join("|");
    // Rust regex has neither lookaround nor backreferences. Reader argument and template
    // bodies are spelled without them; literal-looking runs are rejected after matching.
    let reader_arg_char =
        r"(?:[^()<>|&;$`=\s]|\$(?:\{[A-Za-z_][A-Za-z0-9_]*\}|[A-Za-z_][A-Za-z0-9_]*))";
    let bare_first =
        r"(?:[^\-()<>|&;$`=\s]|\$(?:\{[A-Za-z_][A-Za-z0-9_]*\}|[A-Za-z_][A-Za-z0-9_]*))";
    let reader_args = format!(
        r"(?:[ \t]+(?:-{reader_arg_char}*(?:={reader_arg_char}*)?|{bare_first}{reader_arg_char}*)){{0,24}}[ \t]*"
    );
    let template_path =
        format!(r#"\.?{NAME_PATH}(?:\[\s*(?:'[A-Za-z0-9_.-]+'|"[A-Za-z0-9_.-]+"|[0-9]+)\s*\])*"#);
    let template_body = format!(r"\s*{template_path}(?:\s*\|\s*{NAME_PATH})*\s*");
    let mut pattern = String::new();
    pattern.push_str(r"(?:(?P<name>\\?\$\{(?:env:)?");
    pattern.push_str(NAME_PATH);
    pattern.push_str(r"\}|\$[A-Z_][A-Z0-9_]*|\$env:[A-Za-z_][A-Za-z0-9_]*|\{[A-Za-z_][A-Za-z0-9_.]*\}|%(?:\([A-Za-z_][A-Za-z0-9_]*\))?s|%[A-Z_][A-Z0-9_]*%|(?:\$env|process\.env|import\.meta\.env)\.[A-Za-z_][A-Za-z0-9_]*)");
    pattern.push_str(r"|\$\((?:");
    pattern.push_str(&readers);
    pattern.push(')');
    pattern.push_str(&reader_args);
    pattern.push_str(r"\)|\{\{");
    pattern.push_str(&template_body);
    pattern.push_str(r"\}\}|\{\{\s*\.?");
    pattern.push_str(NAME_PATH);
    pattern.push_str(r"?\}\}|<[A-Za-z][A-Za-z0-9_.-]*>)");
    pattern.push_str(r"[`)\]},;]*");
    if anchored {
        pattern = format!(r"\A{pattern}\z");
    }
    Regex::new(&pattern).expect("credential reference regex")
}

static ANCHORED_REFERENCE: LazyLock<Regex> = LazyLock::new(|| reference_pattern(true));
static REFERENCE_AT: LazyLock<Regex> = LazyLock::new(|| reference_pattern(false));
static ALNUM_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9]{8,}").expect("alnum run regex"));

fn is_reference_match(captures: &regex::Captures<'_>) -> bool {
    if captures.name("name").is_some() {
        return true;
    }
    let matched = captures.get(0).map_or("", |value| value.as_str());
    !ALNUM_RUN.find_iter(matched).any(|run| {
        let text = run.as_str();
        text.len() >= 16 || !text.chars().all(|ch| ch.is_ascii_alphabetic())
    })
}

/// Upstream `is_reference_value`: true when a value is a variable reference, secret-reader
/// substitution, Helm/Jinja template path or docs placeholder rather than a literal credential.
pub fn is_reference_value(value: &str) -> bool {
    let value = value.trim().trim_matches(['"', '\'']);
    ANCHORED_REFERENCE
        .captures(value)
        .is_some_and(|captures| is_reference_match(&captures))
}

/// Upstream `_reference_at`: a reference starting at `pos` and ending at a word boundary.
/// Used where an inline regex stops at the first space of `$(cat key.txt)` or `<token>`.
pub fn reference_at(text: &str, pos: usize) -> bool {
    let Some(captures) = REFERENCE_AT.captures_at(text, pos) else {
        return false;
    };
    let Some(whole) = captures.get(0) else {
        return false;
    };
    if whole.start() != pos || !is_reference_match(&captures) {
        return false;
    }
    whole.end() == text.len()
        || text[whole.end()..]
            .chars()
            .next()
            .is_some_and(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n' | '"' | '\''))
}

#[cfg(test)]
mod tests {
    use super::{is_reference_value, reference_at};

    #[test]
    fn accepts_variables_secret_readers_helm_templates_and_placeholders() {
        for reference in [
            "$TOKEN",
            "$env:SOME_KEY",
            "{token}",
            "%s",
            "%API_KEY%",
            "${SERVICE1_API_KEY}",
            "$(cat k.txt)",
            "$(cat key.txt)",
            "$(cat $HOME/.config/key)",
            "$(op read op://vault/item/field)",
            "$(gh auth token)",
            "$(vault kv get -field=token secret/svc)",
            "{{ secrets.API_KEY }}",
            "{{ secrets['API_KEY'] }}",
            "{{ .Values.dbPassword }}",
            "{{ .Values.dbPassword | b64enc }}",
            "<token>",
        ] {
            assert!(is_reference_value(reference), "{reference}");
        }
        for header_line in ["Bearer ${MCP_SKILLS_API_KEY}", "`Bearer ${$env.SOME_KEY}`"] {
            assert!(!is_reference_value(header_line));
        }
    }

    #[test]
    fn rejects_literals_and_substitutions_whose_arguments_are_the_value() {
        let short = "ab-cd-ef-gh-ij-kl";
        let literal = "opaqueLiteral0123456789abcdef";
        for candidate in [
            literal.to_owned(),
            format!("${{X}}{literal}"),
            format!("${{API_KEY:-{literal}}}"),
            format!("$(echo {literal})"),
            format!("$(printf {literal})"),
            format!("$(cat <<<{short})"),
            format!("$(vault login ${{VAULT_TOKEN:-{short}}})"),
            format!("$(vault login {short})"),
            format!("$(gh auth login --with-token {short})"),
            format!("$(security add-generic-password -s svc -w {short})"),
            format!("$(vault read auth/token/lookup token={short})"),
            format!("{{{{ '{short}' }}}}"),
            format!("{{{{ {short} }}}}"),
            "$opaqueValueWithCapital1234567890".to_owned(),
        ] {
            assert!(!is_reference_value(&candidate), "{candidate}");
        }
    }

    #[test]
    fn reference_at_requires_a_word_boundary_and_whole_substitution() {
        assert!(reference_at("x $(cat key.txt) ok", 2));
        assert!(!reference_at("x $(echo value) ok", 2));
        assert!(reference_at("head {{ secrets.KEY }} tail", 5));
        assert!(!reference_at("head {{ 'literal' }} tail", 5));
    }
}
