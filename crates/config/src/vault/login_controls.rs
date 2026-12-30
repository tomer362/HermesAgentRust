//! Login / checkout form control classifier and guarded vault fill scripts
//! (upstream `agent/vault_login_classifier.py`).
//!
//! Controls inspected in the page are classified into autocomplete tokens, the best password /
//! identifier / checkout field is selected, and the generated JS fill/verify/focus/clear scripts
//! bind their targets to the inspection's per-operation stamp (`data-hermes-vault-slot-<nonce>`)
//! while re-asserting the exact expected origin synchronously before any write. Pure helpers keep
//! the classifier and script construction deterministic for tests.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use super::VaultError;

pub const LOGIN_AUTOFILL_TOKENS: [&str; 4] = ["username", "email", "tel", "current-password"];
pub const PAYMENT_AUTOFILL_TOKENS: [&str; 6] = [
    "cc-number",
    "cc-name",
    "cc-exp",
    "cc-exp-month",
    "cc-exp-year",
    "cc-csc",
];
pub const ADDRESS_AUTOFILL_TOKENS: [&str; 7] = [
    "address-line1",
    "address-line2",
    "address-level2",
    "address-level1",
    "postal-code",
    "country-name",
    "country",
];
/// Canonical payment secret field -> WHATWG autocomplete token.
pub const PAYMENT_FIELD_TOKENS: [(&str, &str); 6] = [
    ("card_number", "cc-number"),
    ("cardholder_name", "cc-name"),
    ("exp_month", "cc-exp-month"),
    ("exp_year", "cc-exp-year"),
    ("cvc", "cc-csc"),
    ("billing_postal_code", "postal-code"),
];
/// Canonical address secret field -> WHATWG autocomplete token.
pub const ADDRESS_FIELD_TOKENS: [(&str, &str); 6] = [
    ("address_line1", "address-line1"),
    ("address_line2", "address-line2"),
    ("city", "address-level2"),
    ("state", "address-level1"),
    ("postal_code", "postal-code"),
    ("country", "country-name"),
];

pub const INSPECTION_STAMP_ATTR: &str = "data-hermes-vault-slot";

const EXCLUDED_AUTOCOMPLETE: [&str; 2] = ["new-password", "one-time-code"];

static RE_EXCLUDED_PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:new|confirm|create|repeat)\s*password\b").expect("excluded password regex")
});
static RE_EMAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:e[\s-]?mail|email address)\b").expect("email regex"));
static RE_TEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:phone|telephone|mobile)\b").expect("phone regex"));
static RE_USERNAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:user\s*name|username|login|account|member|membership|mileageplus)\b")
        .expect("username regex")
});
static RE_OTP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:one[\s-]?time|verification|security|auth(?:entication|enticator)?|2fa|two[\s-]?factor|mfa|totp|otp|",
        r"passcode|sms)\b.*\b(?:code|pin|token)\b|",
        r"\b(?:otp|totp|2fa|mfa|verification\s*code|passcode)\b"
    ))
    .expect("otp regex")
});
static CHECKOUT_HEURISTICS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (
            r"\b(?:card\s*number|cardnumber|ccnumber|cc\s*num|pan)\b",
            "cc-number",
        ),
        (
            r"\b(?:name\s*on\s*card|cardholder|cc\s*name|ccname)\b",
            "cc-name",
        ),
        (r"\b(?:cvc|cvv|csc|security\s*code|card\s*code)\b", "cc-csc"),
        (
            r"\b(?:exp(?:iry|iration)?\s*month|exp\s*mm|ccmonth)\b",
            "cc-exp-month",
        ),
        (
            r"\b(?:exp(?:iry|iration)?\s*year|exp\s*yy(?:yy)?|ccyear)\b",
            "cc-exp-year",
        ),
        (
            r"\b(?:exp(?:iry|iration)?(?:\s*date)?|mm\s*yy|valid\s*thru)\b",
            "cc-exp",
        ),
        (
            r"\b(?:address\s*(?:line\s*)?2|apt|suite|unit)\b",
            "address-line2",
        ),
        (r"\b(?:address(?:\s*line\s*1)?|street)\b", "address-line1"),
        (r"\b(?:city|town|locality)\b", "address-level2"),
        (r"\b(?:state|province|region|county)\b", "address-level1"),
        (r"\b(?:zip|postal|postcode)\b", "postal-code"),
        (r"\b(?:country)\b", "country-name"),
    ]
    .into_iter()
    .map(|(pattern, token)| (Regex::new(pattern).expect("checkout regex"), token))
    .collect()
});

/// Descriptor of a visible input control inspected in the page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoginControl {
    pub autocomplete: String,
    pub form_index: Option<i64>,
    pub index: i64,
    pub label: String,
    pub name: String,
    pub control_type: String,
    pub max_length: Option<i64>,
}

fn value_text(raw: Option<&Value>) -> String {
    match raw {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

fn value_i64(raw: Option<&Value>) -> Option<i64> {
    match raw? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok()))
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        Value::Bool(value) => Some(i64::from(*value)),
        _ => None,
    }
}

impl LoginControl {
    /// Parse one inspected control JSON object, accepting camelCase and snake_case keys.
    pub fn from_dict(raw: &Value) -> Option<Self> {
        let map = raw.as_object()?;
        let form_index = map.get("formIndex").or_else(|| map.get("form_index"));
        let max_length = map.get("maxLength").or_else(|| map.get("max_length"));
        Some(Self {
            autocomplete: value_text(map.get("autocomplete")),
            form_index: value_i64(form_index),
            index: value_i64(map.get("index")).unwrap_or(0),
            label: value_text(map.get("label")),
            name: value_text(map.get("name")),
            control_type: value_text(map.get("type")),
            max_length: value_i64(max_length),
        })
    }
}

/// A classified control with its score and autocomplete token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassifiedLoginControl {
    pub control: LoginControl,
    pub score: i32,
    pub token: String,
}

/// One generated page fill instruction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    pub index: i64,
    pub token: String,
    pub value: String,
}

impl Fill {
    pub fn new(index: i64, token: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            index,
            token: token.into(),
            value: value.into(),
        }
    }
}

fn normalize_text(value: &str) -> String {
    let folded: String = value.nfkd().collect::<String>().to_ascii_lowercase();
    let mut out = String::with_capacity(folded.len());
    let mut pending_space = false;
    for ch in folded.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        } else {
            pending_space = true;
        }
    }
    out
}

fn searchable(control: &LoginControl) -> String {
    let joined = [control.name.as_str(), control.label.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    normalize_text(&joined)
}

fn autocomplete_tokens(control: &LoginControl) -> Vec<String> {
    control
        .autocomplete
        .to_ascii_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Hard exclusions: autocomplete `new-password`/`one-time-code`, or a new/confirm/create/repeat
/// password label/name. Any fallback picker must honour these too.
pub fn is_excluded_login_control(control: &LoginControl) -> bool {
    let tokens = autocomplete_tokens(control);
    if tokens
        .iter()
        .any(|token| EXCLUDED_AUTOCOMPLETE.contains(&token.as_str()))
    {
        return true;
    }
    RE_EXCLUDED_PASSWORD.is_match(&searchable(control))
}

/// Classify one control as a login fill target, or `None`.
pub fn classify_login_control(control: &LoginControl) -> Option<ClassifiedLoginControl> {
    let tokens = autocomplete_tokens(control);
    if tokens
        .iter()
        .any(|token| EXCLUDED_AUTOCOMPLETE.contains(&token.as_str()))
    {
        return None;
    }
    // A login token the page declares outranks label text / exclusions.
    for token in LOGIN_AUTOFILL_TOKENS {
        if tokens.iter().any(|candidate| candidate == token) {
            return Some(ClassifiedLoginControl {
                control: control.clone(),
                score: 100,
                token: token.to_owned(),
            });
        }
    }
    let text = searchable(control);
    if RE_EXCLUDED_PASSWORD.is_match(&text) {
        return None;
    }
    if control.control_type == "password" {
        return Some(ClassifiedLoginControl {
            control: control.clone(),
            score: 90,
            token: "current-password".to_owned(),
        });
    }
    if control.control_type == "email" {
        return Some(ClassifiedLoginControl {
            control: control.clone(),
            score: 85,
            token: "email".to_owned(),
        });
    }
    if control.control_type == "tel" {
        return Some(ClassifiedLoginControl {
            control: control.clone(),
            score: 85,
            token: "tel".to_owned(),
        });
    }
    if RE_EMAIL.is_match(&text) {
        return Some(ClassifiedLoginControl {
            control: control.clone(),
            score: 75,
            token: "email".to_owned(),
        });
    }
    if RE_TEL.is_match(&text) {
        return Some(ClassifiedLoginControl {
            control: control.clone(),
            score: 75,
            token: "tel".to_owned(),
        });
    }
    if RE_USERNAME.is_match(&text) {
        return Some(ClassifiedLoginControl {
            control: control.clone(),
            score: 70,
            token: "username".to_owned(),
        });
    }
    None
}

/// Controls that take a second-factor code (`autocomplete=one-time-code` or OTP-like text/number
/// inputs). Split single-digit boxes are returned in DOM order.
pub fn classify_otp_controls(controls: &[LoginControl]) -> Vec<ClassifiedLoginControl> {
    let mut out = Vec::new();
    for control in controls {
        let tokens = autocomplete_tokens(control);
        if tokens.iter().any(|token| token == "one-time-code") {
            out.push(ClassifiedLoginControl {
                control: control.clone(),
                score: 100,
                token: "one-time-code".to_owned(),
            });
            continue;
        }
        if !matches!(
            control.control_type.as_str(),
            "text" | "tel" | "number" | "password" | ""
        ) {
            continue;
        }
        let text = normalize_text(
            &[control.name.as_str(), control.label.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
        );
        if RE_OTP.is_match(&text) {
            out.push(ClassifiedLoginControl {
                control: control.clone(),
                score: 70,
                token: "one-time-code".to_owned(),
            });
        }
    }
    out
}

/// Select the single best current-password control (highest score, ties by DOM order).
pub fn select_password_fill(classified: &[ClassifiedLoginControl], password: &str) -> Vec<Fill> {
    if password.is_empty() {
        return Vec::new();
    }
    let Some(best) = classified
        .iter()
        .filter(|control| control.token == "current-password")
        .min_by_key(|control| (-control.score, control.control.index))
    else {
        return Vec::new();
    };
    vec![Fill::new(best.control.index, "current-password", password)]
}

/// Classify one control as a checkout payment/address target. Password/email inputs are never
/// checkout targets.
pub fn classify_checkout_control(control: &LoginControl) -> Option<ClassifiedLoginControl> {
    let tokens = autocomplete_tokens(control);
    for token in PAYMENT_AUTOFILL_TOKENS
        .into_iter()
        .chain(ADDRESS_AUTOFILL_TOKENS)
    {
        if tokens.iter().any(|candidate| candidate == token) {
            let normalized = if token == "country" {
                "country-name"
            } else {
                token
            };
            return Some(ClassifiedLoginControl {
                control: control.clone(),
                score: 100,
                token: normalized.to_owned(),
            });
        }
    }
    if matches!(control.control_type.as_str(), "password" | "email") {
        return None;
    }
    let text = searchable(control);
    for (pattern, token) in CHECKOUT_HEURISTICS.iter() {
        if pattern.is_match(&text) {
            return Some(ClassifiedLoginControl {
                control: control.clone(),
                score: 70,
                token: (*token).to_owned(),
            });
        }
    }
    None
}

/// Map a payment/address secret payload onto the best control per autocomplete token.
pub fn select_checkout_fills(
    classified: &[ClassifiedLoginControl],
    secret: &BTreeMap<String, String>,
    field_tokens: &[(&str, &str)],
) -> Vec<Fill> {
    let mut values: Vec<(String, String)> = Vec::new();
    for (field, token) in field_tokens {
        if let Some(value) = secret.get(*field).filter(|value| !value.is_empty()) {
            values.push(((*token).to_owned(), (*value).clone()));
        }
    }
    let month = values
        .iter()
        .find(|(token, _)| token == "cc-exp-month")
        .map(|(_, value)| value.clone());
    let year = values
        .iter()
        .find(|(token, _)| token == "cc-exp-year")
        .map(|(_, value)| value.clone());
    if let (Some(month), Some(year)) = (month, year)
        && !values.iter().any(|(token, _)| token == "cc-exp")
    {
        let month = if month.len() < 2 {
            format!("{month:0>2}")
        } else {
            month
        };
        let year_tail: String = year
            .chars()
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        values.push(("cc-exp".to_owned(), format!("{month}/{year_tail}")));
    }
    let mut fills = Vec::new();
    for (token, value) in &values {
        if let Some(best) = classified
            .iter()
            .filter(|control| control.token == *token)
            .min_by_key(|control| (-control.score, control.control.index))
        {
            fills.push(Fill::new(best.control.index, token.clone(), value.clone()));
        }
    }
    if fills.iter().any(|fill| fill.token == "cc-exp") {
        fills.retain(|fill| !matches!(fill.token.as_str(), "cc-exp-month" | "cc-exp-year"));
    }
    fills
}

/// One-time-code fills: a per-digit split only when the page unmistakably renders a single
/// adjacent same-form run of `maxlength=1` boxes matching the code length.
pub fn build_otp_fills(otp_controls: &[ClassifiedLoginControl], code: &str) -> Vec<Fill> {
    let Some(best) = otp_controls.iter().fold(
        None::<&ClassifiedLoginControl>,
        |current, control| match current {
            Some(existing) if existing.score >= control.score => Some(existing),
            _ => Some(control),
        },
    ) else {
        return Vec::new();
    };
    let mut boxes: Vec<&ClassifiedLoginControl> = otp_controls
        .iter()
        .filter(|control| control.control.max_length == Some(1))
        .collect();
    boxes.sort_by_key(|control| control.control.index);
    let code_len = code.chars().count();
    let first_form = boxes.first().and_then(|control| control.control.form_index);
    let same_form = boxes
        .iter()
        .all(|control| control.control.form_index == first_form);
    let adjacent = boxes
        .windows(2)
        .all(|pair| pair[1].control.index - pair[0].control.index == 1);
    if boxes.len() == code_len && same_form && adjacent && code_len > 0 {
        return boxes
            .iter()
            .zip(code.chars())
            .map(|(control, ch)| Fill::new(control.control.index, "one-time-code", ch.to_string()))
            .collect();
    }
    vec![Fill::new(
        best.control.index,
        "one-time-code",
        code.to_owned(),
    )]
}

fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn guarded(template: &str, expected_origin: &str) -> String {
    let origin_guard = ORIGIN_GUARD_JS.replace("__EXPECTED_ORIGIN__", &js_string(expected_origin));
    template.replace("__ORIGIN_GUARD__", &origin_guard)
}

const ORIGIN_GUARD_JS: &str = r#"  "use strict";
  if (window.location.origin !== __EXPECTED_ORIGIN__) {
    return { __proto__: null, refused: "origin_changed", found: window.location.origin };
  }"#;

const OPTION_MATCH_JS: &str = r#"  const norm = (t) => String(t || "").trim().toLowerCase();
  const optionMatches = (o, value) => {
    const want = norm(value);
    return [o.value, o.textContent].some((t) => norm(t) === want || norm(t) === want.replace(/^0/, ""));
  };"#;

/// JS expression that inspects candidate input/select controls in the document and every open
/// shadow root, stamping each with the operation's nonce attribute.
pub fn build_inspection_js(nonce: &str) -> String {
    INSPECTION_JS_TEMPLATE.replace("__NONCE__", &js_string(nonce))
}

const INSPECTION_JS_TEMPLATE: &str = r#"(() => {
  const nonce = __NONCE__;
  const elements = [];
  const forms = [];
  (function walk(root) {
    for (const e of root.querySelectorAll("*")) {
      if (e.tagName === "INPUT" || e.tagName === "SELECT") elements.push(e);
      else if (e.tagName === "FORM") forms.push(e);
      if (e.shadowRoot) walk(e.shadowRoot);
    }
  })(document);
  elements.forEach((element, index) => element.setAttribute("data-hermes-vault-slot-" + nonce, String(index)));
  const out = elements.flatMap((element, index) => {
    if (element.disabled || element.readOnly) return [];
    if (["hidden", "submit", "button", "reset", "file", "image", "checkbox", "radio"].includes(element.type)) return [];
    const style = getComputedStyle(element);
    if (style.display === "none" || style.visibility === "hidden" || element.getClientRects().length === 0) return [];
    const labels = element.labels ? Array.from(element.labels, (l) => l.textContent || "") : [];
    const ariaText = (element.getAttribute("aria-labelledby") || "")
      .split(/\s+/).filter(Boolean)
      .map((id) => { const r = element.getRootNode(); const n = (r.getElementById ? r.getElementById(id) : null) || document.getElementById(id); return n ? (n.textContent || "") : ""; })
      .join(" ");
    const resolvedFormIndex = element.form ? forms.indexOf(element.form) : -1;
    return [{
      autocomplete: element.getAttribute("autocomplete") || "",
      formIndex: resolvedFormIndex >= 0 ? resolvedFormIndex : null,
      index,
      maxLength: element.maxLength > 0 ? element.maxLength : null,
      label: [
        ...labels,
        element.getAttribute("aria-label") || "",
        ariaText,
        element.getAttribute("placeholder") || "",
        element.getAttribute("title") || "",
      ].join(" "),
      name: [element.name, element.id].join(" "),
      type: element.tagName === "SELECT" ? "select" : (element.type || ""),
    }];
  });
  return JSON.stringify(out);
})()"#;

fn fills_payload(fills: &[Fill]) -> String {
    serde_json::to_string(
        &fills
            .iter()
            .map(|fill| {
                serde_json::json!({
                    "index": fill.index,
                    "token": fill.token,
                    "value": fill.value,
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_owned())
}

fn fill_indices_payload(fills: &[Fill]) -> String {
    serde_json::to_string(
        &fills
            .iter()
            .map(|fill| serde_json::json!({"index": fill.index}))
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_owned())
}

/// JS expression that writes selected controls by their inspection stamp and reports only a
/// filled count. Carries all values, so the origin guard runs before any value is referenced.
pub fn build_fill_js(fills: &[Fill], expected_origin: &str, nonce: &str) -> String {
    guarded(FILL_JS_TEMPLATE, expected_origin)
        .replace("__OPTION_MATCH__", OPTION_MATCH_JS)
        .replace("__FILLS__", &fills_payload(fills))
        .replace("__NONCE__", &js_string(nonce))
}

const FILL_JS_TEMPLATE: &str = r#"(() => {
__ORIGIN_GUARD__
  const fills = __FILLS__;
  const nonce = __NONCE__;
  const slot = "data-hermes-vault-slot-" + nonce;
  const roots = [];
  (function walk(root) {
    roots.push(root);
    for (const e of root.querySelectorAll("*")) if (e.shadowRoot) walk(e.shadowRoot);
  })(document);
  const find = (selector) => roots.flatMap((r) => Array.from(r.querySelectorAll(selector)));
  let filled = 0;
__OPTION_MATCH__
  for (const f of fills) {
    const el = find("[" + slot + '="' + f.index + '"]')[0];
    if (!el || (f.token === "current-password" && el.type !== "password")) continue;
    try {
      if (el.tagName === "SELECT") {
        const opt = Array.from(el.options).find((o) => optionMatches(o, f.value));
        if (opt) { el.value = opt.value; el.dispatchEvent(new Event("change", { bubbles: true, composed: true })); filled += 1; }
        continue;
      }
      el.focus();
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
      if (setter && setter.set) { setter.set.call(el, f.value); } else { el.value = f.value; }
      el.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, data: f.value, inputType: "insertText" }));
      el.dispatchEvent(new Event("change", { bubbles: true, composed: true }));
      if (el.value.length > 0) filled += 1;
    } catch (e) { /* skip */ }
  }
  return { __proto__: null, filled };
})()"#;

/// JS expression that reads the stamped controls back and optionally removes the stamps. Carries
/// all expected values, so it opens with the same in-page origin guard as the fill script.
pub fn build_fill_verify_js(
    fills: &[Fill],
    nonce: &str,
    expected_origin: &str,
    unstamp: bool,
) -> String {
    guarded(VERIFY_JS_TEMPLATE, expected_origin)
        .replace("__OPTION_MATCH__", OPTION_MATCH_JS)
        .replace("__FILLS__", &fills_payload(fills))
        .replace("__NONCE__", &js_string(nonce))
        .replace("__UNSTAMP__", if unstamp { "true" } else { "false" })
}

const VERIFY_JS_TEMPLATE: &str = r#"(() => {
__ORIGIN_GUARD__
  const fills = __FILLS__;
  const nonce = __NONCE__;
  const slot = "data-hermes-vault-slot-" + nonce;
  const roots = [];
  (function walk(root) {
    roots.push(root);
    for (const e of root.querySelectorAll("*")) if (e.shadowRoot) walk(e.shadowRoot);
  })(document);
  const find = (selector) => roots.flatMap((r) => Array.from(r.querySelectorAll(selector)));
__OPTION_MATCH__
  const digitsAndSeparators = (v) => /^[\d\s()+\-./]*$/.test(v) && /\d/.test(v);
  const digits = (v) => v.replace(/\D/g, "");
  const groups = (v) => v.match(/\d+/g) || [];
  const sameDigits = (want, shown) => digits(want) === digits(shown);
  const international = (v) => /^\s*\(?\s*\+/.test(v);
  const plusOnlyLeads = (v) => (v.match(/\+/g) || []).length === (international(v) ? 1 : 0);
  const sameMeaning = {
    "cc-number": sameDigits,
    "postal-code": sameDigits,
    "tel": (want, shown) => plusOnlyLeads(want) && plusOnlyLeads(shown)
      && international(want) === international(shown) && sameDigits(want, shown),
    "cc-exp": (want, shown) => {
      const w = groups(want), g = groups(shown);
      if (g.length === 1) return g[0] === digits(want);
      return g.length === w.length && w.every((part, i) => Number(part) === Number(g[i]));
    },
  };
  const holds = (f, shown) => {
    const want = String(f.value);
    if (shown === want) return true;
    const same = sameMeaning[f.token];
    return Boolean(same) && digitsAndSeparators(want) && digitsAndSeparators(shown) && same(want, shown);
  };
  let landed = 0;
  let reverted = 0;
  const missing = [];
  for (const f of fills) {
    const el = find("[" + slot + '="' + f.index + '"]')[0];
    if (!el) { missing.push(f.index); continue; }
    if (el.tagName === "SELECT") {
      const selected = el.options[el.selectedIndex];
      if (selected && optionMatches(selected, f.value)) landed += 1; else reverted += 1;
      continue;
    }
    if (holds(f, String(el.value))) landed += 1; else reverted += 1;
  }
  if (__UNSTAMP__) find("[" + slot + "]").forEach((n) => n.removeAttribute(slot));
  return { __proto__: null, landed, reverted, missing };
})()"#;

/// JS expression that focuses one stamped field and asserts it really holds focus (and that no
/// frame can take focus before a trusted CDP keystroke).
pub fn build_focus_js(fills: &[Fill], nonce: &str, expected_origin: &str, refocus: bool) -> String {
    let payload = serde_json::to_string(
        &fills
            .iter()
            .map(|fill| serde_json::json!({"index": fill.index, "token": fill.token}))
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_owned());
    guarded(FOCUS_JS_TEMPLATE, expected_origin)
        .replace("__FILLS__", &payload)
        .replace("__NONCE__", &js_string(nonce))
        .replace("__REFOCUS__", if refocus { "true" } else { "false" })
}

const FOCUS_JS_TEMPLATE: &str = r#"(() => {
__ORIGIN_GUARD__
  const fills = __FILLS__;
  const nonce = __NONCE__;
  const slot = "data-hermes-vault-slot-" + nonce;
  const f = fills[0];
  if (!f) return { __proto__: null, refused: "not_found" };
  const roots = [];
  (function walk(root) {
    roots.push(root);
    for (const e of root.querySelectorAll("*")) if (e.shadowRoot) walk(e.shadowRoot);
  })(document);
  const find = (selector) => roots.flatMap((r) => Array.from(r.querySelectorAll(selector)));
  const el = find("[" + slot + '="' + f.index + '"]')[0];
  if (!el) return { __proto__: null, refused: "not_found" };
  if (__REFOCUS__) { try { el.focus(); el.select(); } catch (e) { /* focus can throw on a detached node */ } }
  let active = document.activeElement;
  while (active && active.shadowRoot && active.shadowRoot.activeElement) active = active.shadowRoot.activeElement;
  if (active !== el) return { __proto__: null, refused: "focus_lost", tag: el.tagName, found: active ? active.tagName : null };
  const frameTags = ["IFRAME", "FRAME", "OBJECT", "EMBED"];
  if (find("*").some((e) => frameTags.includes(e.tagName))) return { __proto__: null, refused: "frame_on_page" };
  return { __proto__: null, focused: f.index };
})()"#;

/// JS expression that clears stamped text controls so a masked field can be retyped.
pub fn build_clear_js(fills: &[Fill], nonce: &str, expected_origin: &str) -> String {
    guarded(CLEAR_JS_TEMPLATE, expected_origin)
        .replace("__FILLS__", &fill_indices_payload(fills))
        .replace("__NONCE__", &js_string(nonce))
}

const CLEAR_JS_TEMPLATE: &str = r#"(() => {
__ORIGIN_GUARD__
  const fills = __FILLS__;
  const nonce = __NONCE__;
  const slot = "data-hermes-vault-slot-" + nonce;
  const roots = [];
  (function walk(root) {
    roots.push(root);
    for (const e of root.querySelectorAll("*")) if (e.shadowRoot) walk(e.shadowRoot);
  })(document);
  const find = (selector) => roots.flatMap((r) => Array.from(r.querySelectorAll(selector)));
  let cleared = 0;
  for (const f of fills) {
    const el = find("[" + slot + '="' + f.index + '"]')[0];
    if (!el) continue;
    if (el.tagName === "SELECT") continue;
    const proto = el.tagName === "TEXTAREA" ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, "value");
    if (setter && setter.set) setter.set.call(el, ""); else el.value = "";
    el.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, data: "", inputType: "deleteContentBackward" }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    cleared += 1;
  }
  return { __proto__: null, cleared };
})()"#;

/// In-page origin assertion used before trusted CDP typing.
pub fn build_origin_check_js(expected_origin: &str) -> String {
    format!(
        "(() => {{ if (window.location.origin !== {origin}) return {{ __proto__: null, refused: 'origin_changed', found: window.location.origin }}; return {{ __proto__: null, ok: true }}; }})()",
        origin = js_string(expected_origin)
    )
}

/// JS expression that removes the stamps of one inspection nonce from the page.
pub fn build_unstamp_js(nonce: &str) -> String {
    let slot = js_string(&format!("{INSPECTION_STAMP_ATTR}-{nonce}"));
    format!(
        "(() => {{ const slot = {slot}; const roots = []; (function walk(root) {{ roots.push(root); for (const e of root.querySelectorAll('*')) if (e.shadowRoot) walk(e.shadowRoot); }})(document); const find = (s) => roots.flatMap((r) => Array.from(r.querySelectorAll(s))); find('[' + slot + ']').forEach((n) => n.removeAttribute(slot)); return {{ __proto__: null, unstamped: true }}; }})()"
    )
}

/// Deep frame probe (document + open shadow roots) used to decide whether trusted CDP typing is
/// safe on the page.
pub fn frame_probe_js() -> String {
    r#"((s, shown) => { const w = (r) => Array.from(r.querySelectorAll(s)).some(shown) || Array.from(r.querySelectorAll('*')).some((e) => e.shadowRoot && w(e.shadowRoot)); return w(document); })("iframe, frame, object, embed", () => true)"#.to_owned()
}

/// Parse an inspected control array from a JSON value/string returned by `build_inspection_js`.
pub fn parse_inspected_controls(raw: &Value) -> Result<Vec<LoginControl>, VaultError> {
    let value = match raw {
        Value::String(text) => serde_json::from_str::<Value>(text).map_err(|_| {
            VaultError::InvalidItem("Page input inspection returned no usable controls.".to_owned())
        })?,
        other => other.clone(),
    };
    let items = value.as_array().ok_or_else(|| {
        VaultError::InvalidItem("Page input inspection returned no usable controls.".to_owned())
    })?;
    Ok(items.iter().filter_map(LoginControl::from_dict).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl(
        autocomplete: &str,
        form_index: Option<i64>,
        index: i64,
        label: &str,
        name: &str,
        kind: &str,
    ) -> LoginControl {
        LoginControl {
            autocomplete: autocomplete.to_owned(),
            form_index,
            index,
            label: label.to_owned(),
            name: name.to_owned(),
            control_type: kind.to_owned(),
            max_length: None,
        }
    }

    #[test]
    fn login_classifier_scores_exclusions_and_tokens() {
        for token in LOGIN_AUTOFILL_TOKENS {
            let result = classify_login_control(&ctrl(token, Some(0), 0, "", "", "text")).unwrap();
            assert_eq!(result.token, token);
            assert_eq!(result.score, 100);
        }
        assert!(
            classify_login_control(&ctrl("new-password", Some(0), 0, "", "", "password")).is_none()
        );
        assert!(
            classify_login_control(&ctrl("tel one-time-code", Some(0), 0, "", "", "tel")).is_none()
        );
        for label in [
            "New password",
            "Confirm Password",
            "create-password",
            "Repeat  password",
        ] {
            assert!(
                classify_login_control(&ctrl("", Some(0), 0, label, "", "password")).is_none(),
                "{label}"
            );
        }
        let declared = classify_login_control(&ctrl(
            "current-password",
            Some(0),
            0,
            "Confirm password",
            "pw",
            "password",
        ))
        .unwrap();
        assert_eq!(
            (declared.token.as_str(), declared.score),
            ("current-password", 100)
        );
        assert_eq!(
            classify_login_control(&ctrl("", Some(0), 0, "", "", "password"))
                .unwrap()
                .score,
            90
        );
        assert_eq!(
            classify_login_control(&ctrl("", Some(0), 0, "", "", "email"))
                .unwrap()
                .token,
            "email"
        );
        assert_eq!(
            classify_login_control(&ctrl("", Some(0), 0, "", "", "tel"))
                .unwrap()
                .token,
            "tel"
        );
        assert_eq!(
            classify_login_control(&ctrl("", Some(0), 0, "E-mail address", "", "text"))
                .unwrap()
                .token,
            "email"
        );
        assert_eq!(
            classify_login_control(&ctrl("", Some(0), 0, "", "mobile_number", "text"))
                .unwrap()
                .token,
            "tel"
        );
        assert_eq!(
            classify_login_control(&ctrl("", Some(0), 0, "Username or account", "", "text"))
                .unwrap()
                .token,
            "username"
        );
        assert!(
            classify_login_control(&ctrl("", Some(0), 0, "Search the docs", "", "text")).is_none()
        );
        // NFKD normalization folds accents before the ASCII token heuristics.
        assert_eq!(
            classify_login_control(&ctrl("", Some(0), 0, "E\u{0301}-mail", "", "text"))
                .unwrap()
                .token,
            "email"
        );
    }

    #[test]
    fn password_otp_and_checkout_selection_match_upstream() {
        let user = ClassifiedLoginControl {
            control: ctrl("username", Some(0), 0, "", "", "text"),
            score: 100,
            token: "username".to_owned(),
        };
        let heuristic = ClassifiedLoginControl {
            control: ctrl("", Some(0), 1, "", "", "password"),
            score: 90,
            token: "current-password".to_owned(),
        };
        let exact = ClassifiedLoginControl {
            control: ctrl("current-password", Some(0), 3, "", "", "password"),
            score: 100,
            token: "current-password".to_owned(),
        };
        assert_eq!(
            select_password_fill(&[user.clone(), heuristic, exact], "p"),
            vec![Fill::new(3, "current-password", "p")]
        );
        assert!(select_password_fill(&[user], "p").is_empty());
        assert!(select_password_fill(&[], "") == Vec::<Fill>::new());

        let controls = vec![
            ctrl("", Some(0), 0, "Promo code", "promo", "text"),
            ctrl("", Some(0), 1, "One-time code", "otp", "text"),
            ctrl("one-time-code", Some(0), 2, "", "code", "tel"),
        ];
        let otp = classify_otp_controls(&controls);
        assert_eq!(
            otp.iter().map(|c| c.control.index).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(otp[0].score, 70);
        assert_eq!(otp[1].score, 100);
        assert_eq!(
            build_otp_fills(&otp, "123456"),
            vec![Fill::new(2, "one-time-code", "123456")]
        );

        let mut boxes = Vec::new();
        for index in 0..6 {
            let mut control = ctrl("one-time-code", Some(0), index + 4, "", "", "tel");
            control.max_length = Some(1);
            boxes.push(ClassifiedLoginControl {
                control,
                score: 100,
                token: "one-time-code".to_owned(),
            });
        }
        let split = build_otp_fills(&boxes, "246810");
        assert_eq!(
            split.iter().map(|f| f.index).collect::<Vec<_>>(),
            vec![4, 5, 6, 7, 8, 9]
        );
        assert_eq!(
            split.iter().map(|f| f.value.as_str()).collect::<Vec<_>>(),
            vec!["2", "4", "6", "8", "1", "0"]
        );
        // scattered / wrong-form / non-adjacent / wrong-length boxes stay one field
        let wrong_len = build_otp_fills(&boxes[..5], "246810");
        assert_eq!(wrong_len.len(), 1);
        let mut non_adjacent = boxes.clone();
        non_adjacent[2].control.index = 20;
        assert_eq!(build_otp_fills(&non_adjacent, "246810").len(), 1);
        let mut other_form = boxes.clone();
        other_form[3].control.form_index = Some(1);
        assert_eq!(build_otp_fills(&other_form, "246810").len(), 1);

        assert_eq!(
            classify_checkout_control(&ctrl("country", None, 0, "", "", "select"))
                .unwrap()
                .token,
            "country-name"
        );
        assert!(
            classify_checkout_control(&ctrl("", None, 0, "Card number", "", "password")).is_none()
        );
        assert_eq!(
            classify_checkout_control(&ctrl("", None, 0, "Card number", "", "text"))
                .unwrap()
                .token,
            "cc-number"
        );
        assert_eq!(
            classify_checkout_control(&ctrl("", None, 0, "ZIP code", "", "text"))
                .unwrap()
                .token,
            "postal-code"
        );
        let card = vec![
            ClassifiedLoginControl {
                control: ctrl("cc-number", None, 0, "", "", "text"),
                score: 100,
                token: "cc-number".to_owned(),
            },
            ClassifiedLoginControl {
                control: ctrl("cc-exp-month", None, 1, "", "", "text"),
                score: 100,
                token: "cc-exp-month".to_owned(),
            },
            ClassifiedLoginControl {
                control: ctrl("cc-exp-year", None, 2, "", "", "text"),
                score: 100,
                token: "cc-exp-year".to_owned(),
            },
            ClassifiedLoginControl {
                control: ctrl("cc-exp", None, 3, "", "", "text"),
                score: 100,
                token: "cc-exp".to_owned(),
            },
        ];
        let secret = BTreeMap::from([
            ("card_number".to_owned(), "4111111111111111".to_owned()),
            ("exp_month".to_owned(), "7".to_owned()),
            ("exp_year".to_owned(), "2029".to_owned()),
        ]);
        let fills = select_checkout_fills(&card, &secret, &PAYMENT_FIELD_TOKENS);
        assert_eq!(
            fills,
            vec![
                Fill::new(0, "cc-number", "4111111111111111"),
                Fill::new(3, "cc-exp", "07/29"),
            ]
        );
    }

    #[test]
    fn scripts_guard_origin_stamp_targets_and_never_echo_in_clear_text_metadata() {
        let fills = vec![
            Fill::new(0, "current-password", "hunter2"),
            Fill::new(1, "username", "me@example.com"),
        ];
        let inspect = build_inspection_js("n1");
        assert!(inspect.contains("\"n1\""));
        assert!(inspect.contains("shadowRoot"));
        assert!(inspect.contains("data-hermes-vault-slot-\" + nonce"));
        let fill = build_fill_js(&fills, "https://example.com", "n1");
        assert!(fill.contains("\"https://example.com\""));
        assert!(fill.contains("window.location.origin"));
        assert!(fill.contains("data-hermes-vault-slot-\" + nonce"));
        assert!(fill.contains("\"hunter2\""));
        assert!(!fill.contains("vaultSecret"));
        assert!(fill.find("origin_changed").unwrap() < fill.find("querySelectorAll").unwrap());
        assert!(fill.contains("new InputEvent(\"input\", { bubbles: true, composed: true, data: f.value, inputType: \"insertText\" })"));
        assert!(!fill.contains("removeAttribute("));
        let verify = build_fill_verify_js(&fills, "n1", "https://example.com", true);
        assert!(verify.contains("let reverted = 0;"));
        assert!(verify.contains("if (true) find(\"[\" + slot + \"]\")"));
        let keep = build_fill_verify_js(&fills, "n1", "https://example.com", false);
        assert!(keep.contains("if (false) find("));
        let focus = build_focus_js(&fills[..1], "n1", "https://example.com", true);
        assert!(focus.contains("frame_on_page"));
        assert!(focus.contains("refused: \"focus_lost\""));
        let origin = build_origin_check_js("https://example.com");
        assert!(origin.contains("window.location.origin !== \"https://example.com\""));
        let unstamp = build_unstamp_js("n1");
        assert!(unstamp.contains("\"data-hermes-vault-slot-n1\""));
        assert!(unstamp.contains("unstamped: true"));
        let clear = build_clear_js(&fills[..1], "n1", "https://example.com");
        assert!(clear.contains("cleared"));
        assert!(clear.contains("\"data-hermes-vault-slot-\" + nonce"));
        assert!(!clear.contains("hunter2"));
    }

    #[test]
    fn parses_inspected_controls_and_rejects_malformed_shapes() {
        let parsed = parse_inspected_controls(&serde_json::json!([
            {"autocomplete": "username", "formIndex": 0, "index": 0, "label": "", "name": "user", "type": "text"},
            {"autocomplete": "current-password", "form_index": 0, "index": "1", "label": null, "name": "pw", "type": "password", "max_length": 64},
        ]))
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].index, 1);
        assert_eq!(parsed[1].max_length, Some(64));
        assert!(parse_inspected_controls(&serde_json::json!({"not": "a list"})).is_err());
        assert!(parse_inspected_controls(&Value::String("not json".to_owned())).is_err());
    }
}
