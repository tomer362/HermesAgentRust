//! Bounded LaTeX → Unicode rewriting for transcript math.
//!
//! Mirrors the pure parts of upstream `ui-tui/src/lib/mathUnicode.ts`:
//! symbols, blackboard/calligraphic/fraktur capitals, fractions, scripts,
//! sizing wrappers and `\boxed{}` sentinels. Unknown commands survive
//! verbatim so partial model output stays readable.

pub const BOX_OPEN: char = '\u{0001}';
pub const BOX_CLOSE: char = '\u{0002}';

const SYMBOLS: &[(&str, &str)] = &[
    // Greek lowercase
    ("\\alpha", "α"),
    ("\\beta", "β"),
    ("\\gamma", "γ"),
    ("\\delta", "δ"),
    ("\\epsilon", "ε"),
    ("\\varepsilon", "ε"),
    ("\\zeta", "ζ"),
    ("\\eta", "η"),
    ("\\theta", "θ"),
    ("\\vartheta", "ϑ"),
    ("\\iota", "ι"),
    ("\\kappa", "κ"),
    ("\\lambda", "λ"),
    ("\\mu", "μ"),
    ("\\nu", "ν"),
    ("\\xi", "ξ"),
    ("\\pi", "π"),
    ("\\varpi", "ϖ"),
    ("\\rho", "ρ"),
    ("\\varrho", "ϱ"),
    ("\\sigma", "σ"),
    ("\\varsigma", "ς"),
    ("\\tau", "τ"),
    ("\\upsilon", "υ"),
    ("\\phi", "φ"),
    ("\\varphi", "φ"),
    ("\\chi", "χ"),
    ("\\psi", "ψ"),
    ("\\omega", "ω"),
    // Greek uppercase
    ("\\Gamma", "Γ"),
    ("\\Delta", "Δ"),
    ("\\Theta", "Θ"),
    ("\\Lambda", "Λ"),
    ("\\Xi", "Ξ"),
    ("\\Pi", "Π"),
    ("\\Sigma", "Σ"),
    ("\\Upsilon", "Υ"),
    ("\\Phi", "Φ"),
    ("\\Psi", "Ψ"),
    ("\\Omega", "Ω"),
    // Big operators
    ("\\sum", "∑"),
    ("\\prod", "∏"),
    ("\\coprod", "∐"),
    ("\\int", "∫"),
    ("\\iint", "∬"),
    ("\\iiint", "∭"),
    ("\\oint", "∮"),
    ("\\bigcup", "⋃"),
    ("\\bigcap", "⋂"),
    ("\\bigvee", "⋁"),
    ("\\bigwedge", "⋀"),
    ("\\bigoplus", "⨁"),
    ("\\bigotimes", "⨂"),
    // Calculus
    ("\\partial", "∂"),
    ("\\nabla", "∇"),
    ("\\sqrt", "√"),
    // Sets
    ("\\emptyset", "∅"),
    ("\\varnothing", "∅"),
    ("\\infty", "∞"),
    ("\\in", "∈"),
    ("\\notin", "∉"),
    ("\\ni", "∋"),
    ("\\subset", "⊂"),
    ("\\supset", "⊃"),
    ("\\subseteq", "⊆"),
    ("\\supseteq", "⊇"),
    ("\\subsetneq", "⊊"),
    ("\\supsetneq", "⊋"),
    ("\\cup", "∪"),
    ("\\cap", "∩"),
    ("\\setminus", "∖"),
    ("\\complement", "∁"),
    // Logic
    ("\\forall", "∀"),
    ("\\exists", "∃"),
    ("\\nexists", "∄"),
    ("\\land", "∧"),
    ("\\lor", "∨"),
    ("\\lnot", "¬"),
    ("\\neg", "¬"),
    ("\\therefore", "∴"),
    ("\\because", "∵"),
    // Relations
    ("\\leq", "≤"),
    ("\\le", "≤"),
    ("\\geq", "≥"),
    ("\\ge", "≥"),
    ("\\neq", "≠"),
    ("\\ne", "≠"),
    ("\\ll", "≪"),
    ("\\gg", "≫"),
    ("\\approx", "≈"),
    ("\\equiv", "≡"),
    ("\\cong", "≅"),
    ("\\sim", "∼"),
    ("\\simeq", "≃"),
    ("\\propto", "∝"),
    ("\\perp", "⊥"),
    ("\\parallel", "∥"),
    ("\\models", "⊨"),
    ("\\vdash", "⊢"),
    ("\\mid", "∣"),
    ("\\nmid", "∤"),
    ("\\divides", "∣"),
    // Standalone glyphs
    ("\\blacksquare", "■"),
    ("\\square", "□"),
    ("\\Box", "□"),
    ("\\qed", "∎"),
    ("\\bigstar", "★"),
    ("\\bmod", "mod"),
    ("\\mod", "mod"),
    // Brackets / fences
    ("\\langle", "⟨"),
    ("\\rangle", "⟩"),
    ("\\lceil", "⌈"),
    ("\\rceil", "⌉"),
    ("\\lfloor", "⌊"),
    ("\\rfloor", "⌋"),
    ("\\|", "‖"),
    // Arrows
    ("\\to", "→"),
    ("\\rightarrow", "→"),
    ("\\leftarrow", "←"),
    ("\\leftrightarrow", "↔"),
    ("\\Rightarrow", "⇒"),
    ("\\Leftarrow", "⇐"),
    ("\\Leftrightarrow", "⇔"),
    ("\\implies", "⟹"),
    ("\\impliedby", "⟸"),
    ("\\iff", "⟺"),
    ("\\mapsto", "↦"),
    ("\\hookrightarrow", "↪"),
    ("\\hookleftarrow", "↩"),
    ("\\uparrow", "↑"),
    ("\\downarrow", "↓"),
    ("\\updownarrow", "↕"),
    // Binary operators
    ("\\cdot", "⋅"),
    ("\\cdots", "⋯"),
    ("\\ldots", "…"),
    ("\\dots", "…"),
    ("\\dotsb", "…"),
    ("\\dotsc", "…"),
    ("\\vdots", "⋮"),
    ("\\ddots", "⋱"),
    ("\\times", "×"),
    ("\\div", "÷"),
    ("\\pm", "±"),
    ("\\mp", "∓"),
    ("\\circ", "∘"),
    ("\\bullet", "•"),
    ("\\star", "⋆"),
    ("\\ast", "∗"),
    ("\\oplus", "⊕"),
    ("\\ominus", "⊖"),
    ("\\otimes", "⊗"),
    ("\\odot", "⊙"),
    ("\\diamond", "⋄"),
    ("\\angle", "∠"),
    ("\\triangle", "△"),
    // Spacing
    ("\\,", " "),
    ("\\;", " "),
    ("\\:", " "),
    ("\\!", ""),
    ("\\ ", " "),
    ("\\quad", "  "),
    ("\\qquad", "    "),
    // Functions
    ("\\sin", "sin"),
    ("\\cos", "cos"),
    ("\\tan", "tan"),
    ("\\cot", "cot"),
    ("\\sec", "sec"),
    ("\\csc", "csc"),
    ("\\arcsin", "arcsin"),
    ("\\arccos", "arccos"),
    ("\\arctan", "arctan"),
    ("\\sinh", "sinh"),
    ("\\cosh", "cosh"),
    ("\\tanh", "tanh"),
    ("\\log", "log"),
    ("\\ln", "ln"),
    ("\\exp", "exp"),
    ("\\det", "det"),
    ("\\dim", "dim"),
    ("\\ker", "ker"),
    ("\\lim", "lim"),
    ("\\liminf", "liminf"),
    ("\\limsup", "limsup"),
    ("\\sup", "sup"),
    ("\\inf", "inf"),
    ("\\max", "max"),
    ("\\min", "min"),
    ("\\arg", "arg"),
    ("\\gcd", "gcd"),
    // Escaped literals
    ("\\&", "&"),
    ("\\%", "%"),
    ("\\$", "$"),
    ("\\#", "#"),
    ("\\_", "_"),
    ("\\{", "{"),
    ("\\}", "}"),
];

fn symbol_table() -> Vec<(&'static str, &'static str)> {
    let mut table = SYMBOLS.to_vec();
    table.sort_by_key(|(command, _)| std::cmp::Reverse(command.len()));
    table
}

fn script_map(sigil: char, ch: char) -> Option<char> {
    let sup = match ch {
        '0' => Some('⁰'),
        '1' => Some('¹'),
        '2' => Some('²'),
        '3' => Some('³'),
        '4' => Some('⁴'),
        '5' => Some('⁵'),
        '6' => Some('⁶'),
        '7' => Some('⁷'),
        '8' => Some('⁸'),
        '9' => Some('⁹'),
        '+' => Some('⁺'),
        '-' => Some('⁻'),
        '=' => Some('⁼'),
        '(' => Some('⁽'),
        ')' => Some('⁾'),
        'a' => Some('ᵃ'),
        'b' => Some('ᵇ'),
        'c' => Some('ᶜ'),
        'd' => Some('ᵈ'),
        'e' => Some('ᵉ'),
        'f' => Some('ᶠ'),
        'g' => Some('ᵍ'),
        'h' => Some('ʰ'),
        'i' => Some('ⁱ'),
        'j' => Some('ʲ'),
        'k' => Some('ᵏ'),
        'l' => Some('ˡ'),
        'm' => Some('ᵐ'),
        'n' => Some('ⁿ'),
        'o' => Some('ᵒ'),
        'p' => Some('ᵖ'),
        'r' => Some('ʳ'),
        's' => Some('ˢ'),
        't' => Some('ᵗ'),
        'u' => Some('ᵘ'),
        'v' => Some('ᵛ'),
        'w' => Some('ʷ'),
        'x' => Some('ˣ'),
        'y' => Some('ʸ'),
        'z' => Some('ᶻ'),
        _ => None,
    };
    if sigil == '^' {
        return sup;
    }
    match ch {
        '0'..='9' => char::from_u32(0x2080 + (ch as u32 - '0' as u32)),
        '+' => Some('₊'),
        '-' => Some('₋'),
        '=' => Some('₌'),
        '(' => Some('₍'),
        ')' => Some('₎'),
        'a' => Some('ₐ'),
        'e' => Some('ₑ'),
        'h' => Some('ₕ'),
        'i' => Some('ᵢ'),
        'j' => Some('ⱼ'),
        'k' => Some('ₖ'),
        'l' => Some('ₗ'),
        'm' => Some('ₘ'),
        'n' => Some('ₙ'),
        'o' => Some('ₒ'),
        'p' => Some('ₚ'),
        'r' => Some('ᵣ'),
        's' => Some('ₛ'),
        't' => Some('ₜ'),
        'u' => Some('ᵤ'),
        'v' => Some('ᵥ'),
        'x' => Some('ₓ'),
        _ => None,
    }
}

fn convert_script(input: &str, sigil: char) -> String {
    let mut out = String::new();
    let mut all_mapped = true;
    for ch in input.chars() {
        match script_map(sigil, ch) {
            Some(mapped) => out.push(mapped),
            None => {
                all_mapped = false;
                break;
            }
        }
    }
    if all_mapped {
        return out;
    }
    let trimmed = input.trim();
    if trimmed.chars().count() == 1 {
        format!("{sigil}{trimmed}")
    } else {
        format!("{sigil}({trimmed})")
    }
}

fn read_braced(input: &str, start: usize) -> Option<(String, usize)> {
    if input.as_bytes().get(start) != Some(&b'{') {
        return None;
    }
    let mut depth = 1usize;
    let mut index = start + 1;
    while index < input.len() {
        let ch = input[index..].chars().next()?;
        if ch == '\\' {
            let next = input[index + 1..].chars().next();
            index += 1 + next.map(char::len_utf8).unwrap_or(0);
            continue;
        }
        if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return Some((input[start + 1..index].to_owned(), index + 1));
            }
        } else if ch == '{' {
            depth += 1;
        }
        index += ch.len_utf8();
    }
    None
}

fn is_letter_ending(command: &str) -> bool {
    command
        .chars()
        .last()
        .is_some_and(|ch| ch.is_ascii_alphabetic())
}

fn replace_braced_command<F: FnMut(&str) -> String>(
    input: &str,
    command: &str,
    render: &mut F,
) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    let letter_ending = is_letter_ending(command);
    while let Some(relative) = input[index..].find(command) {
        let start = index + relative;
        let after_command = start + command.len();
        if letter_ending
            && input[after_command..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
        {
            out.push_str(&input[index..after_command]);
            index = after_command;
            continue;
        }
        out.push_str(&input[index..start]);
        let mut p = after_command;
        while let Some(ch) = input[p..].chars().next() {
            if ch == ' ' || ch == '\t' {
                p += 1;
            } else {
                break;
            }
        }
        match read_braced(input, p) {
            Some((content, end)) => {
                let inner = replace_braced_command(&content, command, render);
                out.push_str(&render(&inner));
                index = end;
            }
            None => {
                out.push_str(&input[start..after_command]);
                index = after_command;
            }
        }
    }
    out.push_str(&input[index..]);
    out
}

fn wrap_for_frac(expr: &str) -> String {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('(') && trimmed.ends_with(')') {
        return trimmed.to_owned();
    }
    if trimmed
        .chars()
        .any(|ch| matches!(ch, '+' | '-' | '*' | '/' | ' ' | '\t' | '\n'))
    {
        return format!("({trimmed})");
    }
    trimmed.to_owned()
}

fn replace_fracs(input: &str) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    while let Some(relative) = input[index..].find("\\frac") {
        let start = index + relative;
        let after = start + 5;
        if input[after..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
        {
            out.push_str(&input[index..after]);
            index = after;
            continue;
        }
        out.push_str(&input[index..start]);
        let mut p = after;
        while let Some(ch) = input[p..].chars().next() {
            if ch == ' ' || ch == '\t' {
                p += 1;
            } else {
                break;
            }
        }
        let Some((num, num_end)) = read_braced(input, p) else {
            out.push_str("\\frac");
            index = after;
            continue;
        };
        p = num_end;
        while let Some(ch) = input[p..].chars().next() {
            if ch == ' ' || ch == '\t' {
                p += 1;
            } else {
                break;
            }
        }
        let Some((den, den_end)) = read_braced(input, p) else {
            out.push_str("\\frac");
            index = after;
            continue;
        };
        let num = wrap_for_frac(&replace_fracs(&num));
        let den = wrap_for_frac(&replace_fracs(&den));
        out.push_str(&format!("{num}/{den}"));
        index = den_end;
    }
    out.push_str(&input[index..]);
    out
}

fn strip_commands(input: &str) -> String {
    const STYLE_HINTS: &[&str] = &[
        "\\scriptscriptstyle",
        "\\displaystyle",
        "\\scriptstyle",
        "\\textstyle",
        "\\nolimits",
        "\\limits",
    ];
    const SIZING: &[&str] = &["\\Bigg", "\\bigg", "\\Big", "\\big"];
    let mut out = String::new();
    let mut index = 0usize;
    while index < input.len() {
        let ch = input[index..].chars().next().unwrap();
        if ch != '\\' {
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let rest = &input[index..];
        let mut consumed = 0usize;
        for hint in STYLE_HINTS {
            if rest.starts_with(hint) {
                let after = index + hint.len();
                let next = input[after..].chars().next();
                if !next.is_some_and(|c| c.is_ascii_alphabetic()) {
                    consumed = hint.len();
                    let mut skip = after;
                    while let Some(c) = input[skip..].chars().next() {
                        if c.is_whitespace() {
                            skip += c.len_utf8();
                        } else {
                            break;
                        }
                    }
                    index = skip;
                    break;
                }
            }
        }
        if consumed > 0 {
            continue;
        }
        for left in ["\\left", "\\right"] {
            if rest.starts_with(left) {
                let after = index + left.len();
                if !input[after..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                {
                    index = after;
                    if input[index..].starts_with('.') {
                        index += 1;
                    }
                    consumed = left.len();
                    break;
                }
            }
        }
        if consumed > 0 {
            continue;
        }
        for size in SIZING {
            if rest.starts_with(size) {
                let mut after = index + size.len();
                if let Some(ch) = input[after..].chars().next()
                    && matches!(ch, 'l' | 'r' | 'm')
                {
                    after += 1;
                }
                if !input[after..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                {
                    index = after;
                    consumed = size.len();
                    break;
                }
            }
        }
        if consumed > 0 {
            continue;
        }
        out.push('\\');
        index += 1;
    }
    out
}

fn replace_symbols(input: &str) -> String {
    let symbols = symbol_table();
    let mut out = String::new();
    let mut index = 0usize;
    while index < input.len() {
        let ch = input[index..].chars().next().unwrap();
        if ch == '\\' {
            let mut matched = None;
            for (command, replacement) in &symbols {
                if input[index..].starts_with(command) {
                    let after = index + command.len();
                    if is_letter_ending(command)
                        && input[after..]
                            .chars()
                            .next()
                            .is_some_and(|next| next.is_ascii_alphabetic())
                    {
                        continue;
                    }
                    matched = Some((*command, *replacement));
                    break;
                }
            }
            if let Some((command, replacement)) = matched {
                out.push_str(replacement);
                index += command.len();
                continue;
            }
        }
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn replace_scripts(input: &str) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    while index < input.len() {
        let ch = input[index..].chars().next().unwrap();
        if ch == '^' || ch == '_' {
            let mut p = index + 1;
            while let Some(ws) = input[p..].chars().next() {
                if ws == ' ' || ws == '\t' {
                    p += ws.len_utf8();
                } else {
                    break;
                }
            }
            if let Some((body, end)) = read_braced(input, p) {
                out.push_str(&convert_script(&body, ch));
                index = end;
                continue;
            }
            if let Some(next) = input[index + 1..].chars().next()
                && (next.is_ascii_alphanumeric() || matches!(next, '+' | '-' | '='))
                && let Some(mapped) = script_map(ch, next)
            {
                out.push(mapped);
                index += 1 + next.len_utf8();
                continue;
            }
        }
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// Convert a bounded LaTeX math expression into readable Unicode.
#[allow(clippy::single_element_loop)]
pub fn tex_to_unicode(input: &str) -> String {
    let mut value = input.to_owned();

    for (command, map) in [("\\mathbb", |ch: char| match ch {
        'A' => Some('𝔸'),
        'B' => Some('𝔹'),
        'C' => Some('ℂ'),
        'D' => Some('𝔻'),
        'E' => Some('𝔼'),
        'F' => Some('𝔽'),
        'G' => Some('𝔾'),
        'H' => Some('ℍ'),
        'I' => Some('𝕀'),
        'J' => Some('𝕁'),
        'K' => Some('𝕂'),
        'L' => Some('𝕃'),
        'M' => Some('𝕄'),
        'N' => Some('ℕ'),
        'O' => Some('𝕆'),
        'P' => Some('ℙ'),
        'Q' => Some('ℚ'),
        'R' => Some('ℝ'),
        'S' => Some('𝕊'),
        'T' => Some('𝕋'),
        'U' => Some('𝕌'),
        'V' => Some('𝕍'),
        'W' => Some('𝕎'),
        'X' => Some('𝕏'),
        'Y' => Some('𝕐'),
        'Z' => Some('ℤ'),
        _ => None,
    })] {
        let mut render = |inner: &str| {
            let mut chars = inner.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => map(ch)
                    .map(|replacement| replacement.to_string())
                    .unwrap_or_else(|| format!("{command}{{{inner}}}")),
                _ => format!("{command}{{{inner}}}"),
            }
        };
        value = replace_braced_command(&value, command, &mut render);
    }
    for (command, map) in [("\\mathcal", |ch: char| match ch {
        'A' => Some('𝒜'),
        'B' => Some('ℬ'),
        'C' => Some('𝒞'),
        'D' => Some('𝒟'),
        'E' => Some('ℰ'),
        'F' => Some('ℱ'),
        'G' => Some('𝒢'),
        'H' => Some('ℋ'),
        'I' => Some('ℐ'),
        'J' => Some('𝒥'),
        'K' => Some('𝒦'),
        'L' => Some('ℒ'),
        'M' => Some('ℳ'),
        'N' => Some('𝒩'),
        'O' => Some('𝒪'),
        'P' => Some('𝒫'),
        'Q' => Some('𝒬'),
        'R' => Some('ℛ'),
        'S' => Some('𝒮'),
        'T' => Some('𝒯'),
        'U' => Some('𝒰'),
        'V' => Some('𝒱'),
        'W' => Some('𝒲'),
        'X' => Some('𝒳'),
        'Y' => Some('𝒴'),
        'Z' => Some('𝒵'),
        _ => None,
    })] {
        let mut render = |inner: &str| {
            let mut chars = inner.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => map(ch)
                    .map(|replacement| replacement.to_string())
                    .unwrap_or_else(|| format!("{command}{{{inner}}}")),
                _ => format!("{command}{{{inner}}}"),
            }
        };
        value = replace_braced_command(&value, command, &mut render);
    }
    for (command, map) in [("\\mathfrak", |ch: char| match ch {
        'A' => Some('𝔄'),
        'B' => Some('𝔅'),
        'C' => Some('ℭ'),
        'D' => Some('𝔇'),
        'E' => Some('𝔈'),
        'F' => Some('𝔉'),
        'G' => Some('𝔊'),
        'H' => Some('ℌ'),
        'I' => Some('ℑ'),
        'J' => Some('𝔍'),
        'K' => Some('𝔎'),
        'L' => Some('𝔏'),
        'M' => Some('𝔐'),
        'N' => Some('𝔑'),
        'O' => Some('𝔒'),
        'P' => Some('𝔓'),
        'Q' => Some('𝔔'),
        'R' => Some('ℜ'),
        'S' => Some('𝔖'),
        'T' => Some('𝔗'),
        'U' => Some('𝔘'),
        'V' => Some('𝔙'),
        'W' => Some('𝔚'),
        'X' => Some('𝔛'),
        'Y' => Some('𝔜'),
        'Z' => Some('ℨ'),
        _ => None,
    })] {
        let mut render = |inner: &str| {
            let mut chars = inner.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => map(ch)
                    .map(|replacement| replacement.to_string())
                    .unwrap_or_else(|| format!("{command}{{{inner}}}")),
                _ => format!("{command}{{{inner}}}"),
            }
        };
        value = replace_braced_command(&value, command, &mut render);
    }

    for wrapper in [
        "\\mathbf",
        "\\mathit",
        "\\mathrm",
        "\\text",
        "\\operatorname",
    ] {
        let mut render = |inner: &str| inner.to_owned();
        value = replace_braced_command(&value, wrapper, &mut render);
    }
    for (command, combining) in [
        ("\\overline", '\u{0305}'),
        ("\\hat", '\u{0302}'),
        ("\\bar", '\u{0304}'),
        ("\\tilde", '\u{0303}'),
        ("\\vec", '\u{20D7}'),
        ("\\dot", '\u{0307}'),
        ("\\ddot", '\u{0308}'),
    ] {
        let mut render = |inner: &str| format!("{inner}{combining}");
        value = replace_braced_command(&value, command, &mut render);
    }

    value = replace_fracs(&value);

    for command in ["\\boxed", "\\fbox"] {
        let mut render = |inner: &str| format!("{BOX_OPEN}{}{BOX_CLOSE}", inner.trim());
        value = replace_braced_command(&value, command, &mut render);
    }

    let mut xrightarrow = |inner: &str| format!("─{}→", inner.trim());
    value = replace_braced_command(&value, "\\xrightarrow", &mut xrightarrow);
    let mut xleftarrow = |inner: &str| format!("←{}─", inner.trim());
    value = replace_braced_command(&value, "\\xleftarrow", &mut xleftarrow);
    value = value
        .replace("\\Longrightarrow", "⟹")
        .replace("\\Longleftarrow", "⟸")
        .replace("\\Longleftrightarrow", "⟺");

    for (command, _render) in [("\\pmod", "mod"), ("\\pod", ""), ("\\tag", "")] {
        let mut closure = |inner: &str| {
            if command == "\\pmod" {
                format!("(mod {})", inner.trim())
            } else {
                format!("({})", inner.trim())
            }
        };
        value = replace_braced_command(&value, command, &mut closure);
    }

    value = strip_commands(&value);
    value = replace_symbols(&value);
    replace_scripts(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_symbols_fractions_scripts_and_boxes() {
        assert_eq!(tex_to_unicode("\\alpha + \\beta"), "α + β");
        assert_eq!(
            tex_to_unicode("\\sum_{n=0}^{\\infty} \\frac{1}{n!}"),
            "∑ₙ₌₀^∞ 1/n!"
        );
        assert_eq!(tex_to_unicode("\\frac{n+1}{2}"), "(n+1)/2");
        assert_eq!(tex_to_unicode("\\frac{1}{\\frac{1}{x}}"), "1/(1/x)");
        assert_eq!(tex_to_unicode("\\mathbb{R} \\subset \\mathbb{Z}"), "ℝ ⊂ ℤ");
        assert_eq!(tex_to_unicode("\\mathbb{NN}"), "\\mathbb{NN}");
        assert_eq!(tex_to_unicode("\\leqq"), "\\leqq");
        assert_eq!(tex_to_unicode("\\alphabet"), "\\alphabet");
        assert_eq!(tex_to_unicode("e^{i\\pi}"), "e^(iπ)");
        assert_eq!(tex_to_unicode("\\displaystyle x + y"), "x + y");
        assert_eq!(tex_to_unicode("\\bigl[ x \\bigr]"), "[ x ]");
        assert_eq!(tex_to_unicode("a \\equiv b \\pmod{p}"), "a ≡ b (mod p)");
        assert_eq!(tex_to_unicode("x = y \\tag{24}"), "x = y (24)");
        assert_eq!(
            tex_to_unicode("\\boxed{x^{n+1}}"),
            format!("{BOX_OPEN}xⁿ⁺¹{BOX_CLOSE}")
        );
    }
}
