use regex::Regex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub use crate::drpl_catalog_data::{DRPL_CATALOG_COMPONENTS, EPL_KEYWORDS};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DrplDiagnostic {
    pub line: usize,
    pub message: String,
    pub severity: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DrplTranspileResult {
    pub js_code: String,
    pub diagnostics: Vec<DrplDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrecompiledDrplBlock {
    pub index: usize,
    pub header_line: String,
    pub js_code: String,
    pub diagnostics: Vec<DrplDiagnostic>,
}

const FORBIDDEN_IDENTIFIERS: &[&str] = &[
    "window", "document", "globalThis", "top", "parent", "frames", "fetch",
    "XMLHttpRequest", "WebSocket", "EventSource", "eval", "Function", "setTimeout",
    "setInterval", "Reflect", "Proxy", "import", "localStorage", "sessionStorage",
    "indexedDB", "navigator", "location", "history", "importScripts", "__proto__", "constructor",
];

const DRPL_EXTRA_COMPONENTS: &[&str] = &[
    "move3d",
    "rotate3d",
    "scale3d",
    "move2d",
    "dragon3d",
    "forest3d",
    "character3d",
    "projectile3d",
];

const DRPL_HELPER_FN_NAMES: &[&str] = &[
    "setUI", "getUI", "pushChart", "logTerminal", "setVar", "getVar", "getProp", "get2D",
    "shake", "playSfx", "distance3d", "lerp", "clamp", "rand", "randInt", "print", "vec2",
    "vec3", "emit", "onEvent", "storage_load", "storage_save", "isKeyDown",
];

fn component_category_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| DRPL_CATALOG_COMPONENTS.iter().copied().collect())
}

fn component_fn_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        let mut s = HashSet::with_capacity(DRPL_CATALOG_COMPONENTS.len() + DRPL_EXTRA_COMPONENTS.len());
        for (name, _) in DRPL_CATALOG_COMPONENTS {
            s.insert(*name);
        }
        for name in DRPL_EXTRA_COMPONENTS {
            s.insert(*name);
        }
        s
    })
}

fn helper_fn_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| DRPL_HELPER_FN_NAMES.iter().copied().collect())
}

pub fn is_difrenopt_start_line(trimmed_line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(?i)(?:create\s+)?difrenopt(?:\s*\{[^}]*\})?\s*$").unwrap());
    re.is_match(trimmed_line)
}

fn is_drpl_end_block_opener(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
        return false;
    }
    static HOOK_RE: OnceLock<Regex> = OnceLock::new();
    static HOOK_PARAM_RE: OnceLock<Regex> = OnceLock::new();
    static IF_THEN_RE: OnceLock<Regex> = OnceLock::new();
    static REP_RE: OnceLock<Regex> = OnceLock::new();

    let hook_re = HOOK_RE.get_or_init(|| {
        Regex::new(r"^(?i)(started\?|frame\?|update\?|render\?|clicked\?|key_pressed\?|timer_tick\?|collided\?)\b").unwrap()
    });
    if hook_re.is_match(trimmed) {
        let param_re =
            HOOK_PARAM_RE.get_or_init(|| Regex::new(r"\{\s*[a-zA-Z0-9_]+\s*=").unwrap());
        return !trimmed.contains('{') || param_re.is_match(trimmed);
    }
    if trimmed.ends_with('{') {
        return false;
    }
    let if_then_re = IF_THEN_RE.get_or_init(|| Regex::new(r"(?i)^if\b.*\bthen$").unwrap());
    if if_then_re.is_match(trimmed) {
        return true;
    }
    let rep_re = REP_RE.get_or_init(|| Regex::new(r"(?i)^(repeat|forever|object)\b").unwrap());
    if !rep_re.is_match(trimmed) || trimmed.contains('{') {
        return false;
    }
    if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("object") && trimmed.contains('=') {
        return false;
    }
    true
}

pub fn extract_difrenopt_block(lines: &[&str], start_idx: usize) -> (Vec<String>, usize) {
    static END_COMMENT_RE: OnceLock<Regex> = OnceLock::new();
    let end_re = END_COMMENT_RE.get_or_init(|| Regex::new(r"(?i)^end\s*(?:#|//|$)").unwrap());

    let mut drpl_lines = Vec::new();
    let mut depth = 0usize;
    let mut i = start_idx;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if !trimmed.is_empty() && !trimmed.starts_with("//") && !trimmed.starts_with('#') {
            if is_drpl_end_block_opener(trimmed) {
                depth += 1;
            } else if trimmed == "end" || end_re.is_match(trimmed) {
                if depth == 0 {
                    return (drpl_lines, i + 1);
                }
                depth -= 1;
            }
        }
        drpl_lines.push(lines[i].to_string());
        i += 1;
    }

    (drpl_lines, i)
}

pub fn prepare_code_with_precompiled_drpl(raw_code: &str) -> (String, Vec<PrecompiledDrplBlock>) {
    let normalized = raw_code.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut drpl_blocks = Vec::new();

    static HAS_BRACES_RE: OnceLock<Regex> = OnceLock::new();
    let has_braces_re = HAS_BRACES_RE.get_or_init(|| Regex::new(r"\{[^}]*\}").unwrap());
    static END_BRACE_RE: OnceLock<Regex> = OnceLock::new();
    let end_brace_re = END_BRACE_RE.get_or_init(|| Regex::new(r"\}\s*$").unwrap());

    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if is_difrenopt_start_line(trimmed) {
            let (drpl_lines, next_idx) = extract_difrenopt_block(&lines, i + 1);
            let dedented = drpl_lines
                .iter()
                .map(|l| l.strip_prefix("  ").unwrap_or(l.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            let result = transpile_drpl(&dedented);
            let block_idx = drpl_blocks.len();
            drpl_blocks.push(PrecompiledDrplBlock {
                index: block_idx,
                header_line: trimmed.to_string(),
                js_code: result.js_code,
                diagnostics: result.diagnostics,
            });
            if has_braces_re.is_match(trimmed) {
                let updated = end_brace_re
                    .replace(trimmed, format!(", __drplIndex={block_idx}}}").as_str())
                    .to_string();
                out_lines.push(updated);
            } else {
                out_lines.push(format!("{trimmed} {{__drplIndex={block_idx}}}"));
            }
            out_lines.push("end".to_string());
            i = next_idx;
            continue;
        }
        out_lines.push(lines[i].to_string());
        i += 1;
    }

    (out_lines.join("\n"), drpl_blocks)
}

fn mask_strings_and_comments(source: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = source.chars().collect();
    let mut strings = Vec::new();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if (ch == '/' && next == Some('/')) || ch == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            if i + 1 < chars.len() {
                i += 2;
            } else {
                break;
            }
            continue;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let mut literal = String::new();
            literal.push(quote);
            i += 1;
            while i < chars.len() {
                let c = chars[i];
                literal.push(c);
                if c == '\\' && i + 1 < chars.len() {
                    i += 1;
                    literal.push(chars[i]);
                    i += 1;
                    continue;
                }
                if c == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let idx = strings.len();
            strings.push(literal);
            out.push_str(&format!("__STR_{idx}__"));
            continue;
        }

        out.push(ch);
        i += 1;
    }

    (out, strings)
}

fn unmask_strings(code: &str, strings: &[String]) -> String {
    static STR_RE: OnceLock<Regex> = OnceLock::new();
    let re = STR_RE.get_or_init(|| Regex::new(r"__STR_(\d+)__").unwrap());
    re.replace_all(code, |caps: &regex::Captures| {
        let idx = caps[1].parse::<usize>().unwrap_or(usize::MAX);
        strings.get(idx).cloned().unwrap_or_else(|| "\"\"".to_string())
    })
    .into_owned()
}

fn split_top_level_args(arg_text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut curr = String::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;

    for c in arg_text.chars() {
        match c {
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            '{' => brace += 1,
            '}' => brace -= 1,
            _ => {}
        }
        if c == ',' && paren == 0 && bracket == 0 && brace == 0 {
            let trimmed = curr.trim();
            if !trimmed.is_empty() {
                args.push(trimmed.to_string());
            }
            curr.clear();
        } else {
            curr.push(c);
        }
    }
    let trimmed = curr.trim();
    if !trimmed.is_empty() {
        args.push(trimmed.to_string());
    }
    args
}

fn parse_named_arg(arg: &str) -> Option<(&str, &str)> {
    let bytes = arg.as_bytes();
    if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return None;
    }
    let mut idx = 1usize;
    while idx < bytes.len() && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_') {
        idx += 1;
    }
    let name = &arg[..idx];
    let mut ws = idx;
    while ws < bytes.len() && bytes[ws].is_ascii_whitespace() {
        ws += 1;
    }
    if ws >= bytes.len() || bytes[ws] != b'=' {
        return None;
    }
    if let Some(&next) = bytes.get(ws + 1) {
        if next == b'=' || next == b'>' {
            return None;
        }
    }
    let rhs = arg[ws + 1..].trim();
    if rhs.is_empty() {
        return None;
    }
    Some((name, rhs))
}

fn transform_call_arguments(args_str: &str, is_component_fn: bool) -> String {
    let args = split_top_level_args(args_str);
    if args.is_empty() {
        return if is_component_fn {
            "{}".to_string()
        } else {
            String::new()
        };
    }

    let mut named_entries = Vec::new();
    let mut positional_args = Vec::new();
    let mut has_named = false;

    for a in &args {
        if let Some((k, v)) = parse_named_arg(a) {
            has_named = true;
            named_entries.push(format!("{k}: {v}"));
        } else {
            positional_args.push(a.clone());
        }
    }

    if is_component_fn {
        if has_named && positional_args.is_empty() {
            return format!("{{ {} }}", named_entries.join(", "));
        }
        if has_named && !positional_args.is_empty() {
            return format!(
                "{{ _args: [{}], {} }}",
                positional_args.join(", "),
                named_entries.join(", ")
            );
        }
        if positional_args.len() == 1 && positional_args[0].starts_with('{') {
            return positional_args[0].clone();
        }
        return format!("{{ _args: [{}] }}", positional_args.join(", "));
    }

    if has_named {
        let obj = format!("{{ {} }}", named_entries.join(", "));
        if !positional_args.is_empty() {
            return format!("{}, {obj}", positional_args.join(", "));
        }
        return obj;
    }
    positional_args.join(", ")
}

fn transform_drpl_calls(code: &str) -> String {
    static ID_OPEN_RE: OnceLock<Regex> = OnceLock::new();
    static DECL_RE: OnceLock<Regex> = OnceLock::new();
    let id_re = ID_OPEN_RE.get_or_init(|| Regex::new(r"^([a-zA-Z_][a-zA-Z0-9_]*)\s*\(").unwrap());
    let decl_re = DECL_RE.get_or_init(|| {
        Regex::new(r"\b(def|fn|func|function|void|int|float|double|bool|string)\s+$").unwrap()
    });

    let comp_set = component_fn_set();
    let help_set = helper_fn_set();

    let mut out = String::with_capacity(code.len());
    let mut i = 0usize;

    while i < code.len() {
        let slice = &code[i..];
        if let Some(caps) = id_re.captures(slice) {
            let full_match = caps.get(0).unwrap();
            let fn_name = &caps[1];
            let prev_char = code[..i].chars().next_back();
            let is_method_access = prev_char == Some('.');
            let prefix_start = code[..i]
                .char_indices()
                .rev()
                .nth(15)
                .map(|(idx, _)| idx)
                .unwrap_or(0);
            let is_decl = decl_re.is_match(&code[prefix_start..i]);
            let is_ident_boundary = prev_char.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');

            let is_comp = comp_set.contains(fn_name);
            let is_help = help_set.contains(fn_name);

            if is_ident_boundary && !is_method_access && !is_decl && (is_comp || is_help) {
                let open_paren_byte = i + full_match.end() - 1;
                let mut depth = 1usize;
                let mut j = open_paren_byte + 1;
                for (offset, ch) in code[open_paren_byte + 1..].char_indices() {
                    if ch == '(' {
                        depth += 1;
                    } else if ch == ')' {
                        depth -= 1;
                        if depth == 0 {
                            j = open_paren_byte + 1 + offset + 1;
                            break;
                        }
                    }
                    j = open_paren_byte + 1 + offset + ch.len_utf8();
                }

                let inner_end = if depth == 0 { j - 1 } else { code.len() };
                let inner_args = &code[open_paren_byte + 1..inner_end];
                let transformed_inner = transform_drpl_calls(inner_args);
                if is_comp {
                    let arg_obj = transform_call_arguments(&transformed_inner, true);
                    out.push_str(&format!("rt.spawn(\"{fn_name}\", {arg_obj})"));
                } else {
                    let fn_args = transform_call_arguments(&transformed_inner, false);
                    out.push_str(&format!("rt.{fn_name}({fn_args})"));
                }
                i = j;
                continue;
            }
        }

        let ch = slice.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn parse_inline_params(settings_str: &str) -> HashMap<String, String> {
    let mut res = HashMap::new();
    if settings_str.is_empty() {
        return res;
    }
    for part in settings_str.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            let kt = k.trim();
            let vt = v.trim();
            if !kt.is_empty() {
                res.insert(kt.to_string(), vt.to_string());
            }
        }
    }
    res
}

fn validate_basic_js_syntax(js_code: &str) -> Option<String> {
    let mut stack: Vec<char> = Vec::new();
    let chars: Vec<char> = js_code.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '\\' {
                    i += 2;
                    continue;
                }
                if ch == quote {
                    closed = true;
                    i += 1;
                    break;
                }
                if quote != '`' && ch == '\n' {
                    return Some("Unterminated string literal".to_string());
                }
                i += 1;
            }
            if !closed {
                return Some("Unterminated string literal".to_string());
            }
            continue;
        }
        match c {
            '(' | '[' | '{' => stack.push(c),
            ')' => {
                if stack.pop() != Some('(') {
                    return Some("Unexpected ')'".to_string());
                }
            }
            ']' => {
                if stack.pop() != Some('[') {
                    return Some("Unexpected ']'".to_string());
                }
            }
            '}' if stack.pop() != Some('{') => {
                return Some("Unexpected '}'".to_string());
            }
            _ => {}
        }
        i += 1;
    }
    if let Some(unclosed) = stack.last() {
        return Some(format!("Unclosed '{unclosed}'"));
    }
    None
}

#[derive(Clone, Copy)]
enum BlockKind {
    EplHook,
    EplControl,
    Brace,
}

struct BlockFrame {
    kind: BlockKind,
    in_class: bool,
}

fn replace_pythonic_logical_ops(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &line[i..];
        let prev_char = line[..i].chars().next_back();
        let at_start = prev_char.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '.');

        if at_start {
            for (kw, rep, consume_ws) in [("and", "&&", false), ("or", "||", false), ("not", "!", true)] {
                if let Some(after) = rest.strip_prefix(kw) {
                    let next_char = after.chars().next();
                    let next_is_boundary =
                        next_char.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
                    let after_trimmed = after.trim_start();
                    let next_is_key_colon = after_trimmed.starts_with(':')
                        || (after_trimmed.starts_with('=') && !after_trimmed.starts_with("=="));
                    if next_is_boundary && !next_is_key_colon && (!consume_ws || after.starts_with(char::is_whitespace)) {
                        out.push_str(rep);
                        i += kw.len();
                        if consume_ws {
                            let ws_len = after.len() - after_trimmed.len();
                            i += ws_len;
                        }
                        continue;
                    }
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn transpile_drpl(source: &str) -> DrplTranspileResult {
    let mut diagnostics = Vec::new();
    if source.trim().is_empty() {
        return DrplTranspileResult {
            js_code: String::new(),
            diagnostics,
        };
    }

    let (masked, strings) = mask_strings_and_comments(source);
    let normalized_masked = masked.replace("\r\n", "\n");
    let raw_lines: Vec<&str> = normalized_masked.split('\n').collect();

    // Forbidden identifiers check
    static FORBIDDEN_RE_MAP: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    let forbidden_res = FORBIDDEN_RE_MAP.get_or_init(|| {
        FORBIDDEN_IDENTIFIERS
            .iter()
            .map(|&ident| (ident, Regex::new(&format!(r"\b{ident}\b")).unwrap()))
            .collect()
    });

    for (line_idx, line) in raw_lines.iter().enumerate() {
        for (forbidden, re) in forbidden_res {
            if re.is_match(line) {
                diagnostics.push(DrplDiagnostic {
                    line: line_idx + 1,
                    message: format!(
                        "Security sandbox: \"{forbidden}\" is restricted inside DRPL. Use DRPL components and runtime helpers instead."
                    ),
                    severity: "error",
                });
            }
        }
    }

    if diagnostics.iter().any(|d| d.severity == "error") {
        return DrplTranspileResult {
            js_code: String::new(),
            diagnostics,
        };
    }

    // Compatibility analysis
    let mut has_use3d = false;
    let mut has_use2d = false;
    let mut first_3d_line: Option<usize> = None;
    let mut first_3d_name = String::new();
    let mut first_2d_line: Option<usize> = None;
    let mut first_2d_name = String::new();

    static CALL_SCAN_RE: OnceLock<Regex> = OnceLock::new();
    let call_scan_re = CALL_SCAN_RE.get_or_init(|| Regex::new(r"\b([a-zA-Z_][a-zA-Z0-9_]*)\s*\(").unwrap());
    let cat_map = component_category_map();

    for (line_idx, line) in raw_lines.iter().enumerate() {
        for caps in call_scan_re.captures_iter(line) {
            let fn_name = &caps[1];
            if fn_name == "use3d" {
                has_use3d = true;
                if first_3d_line.is_none() {
                    first_3d_line = Some(line_idx + 1);
                    first_3d_name = fn_name.to_string();
                }
            } else if fn_name == "use2d" {
                has_use2d = true;
                if first_2d_line.is_none() {
                    first_2d_line = Some(line_idx + 1);
                    first_2d_name = fn_name.to_string();
                }
            } else {
                let comp_cat = cat_map.get(fn_name).copied();
                let is_3d = comp_cat == Some("3d")
                    || (fn_name.ends_with("3d")
                        && !matches!(fn_name, "distance3d" | "move3d" | "rotate3d" | "scale3d"));
                let is_2d = comp_cat == Some("2d")
                    || (fn_name.ends_with("2d") && !matches!(fn_name, "sfx2d" | "move2d"));
                if is_3d && first_3d_line.is_none() {
                    first_3d_line = Some(line_idx + 1);
                    first_3d_name = fn_name.to_string();
                } else if is_2d && first_2d_line.is_none() {
                    first_2d_line = Some(line_idx + 1);
                    first_2d_name = fn_name.to_string();
                }
            }
        }
    }

    if (has_use3d || first_3d_line.is_some()) && (has_use2d || first_2d_line.is_some()) {
        let l = first_3d_line.unwrap_or(1).max(first_2d_line.unwrap_or(1));
        let n3 = if first_3d_name.is_empty() { "use3d" } else { &first_3d_name };
        let n2 = if first_2d_name.is_empty() { "use2d" } else { &first_2d_name };
        diagnostics.push(DrplDiagnostic {
            line: l,
            message: format!(
                "3D + 2D conflict: \"{n3}\" and \"{n2}\" should not be mixed directly (combine 3D + ui_*/sfx2d OR 2D + ui_*/sfx2d, or use mode=\"hybrid\")."
            ),
            severity: "warning",
        });
    } else {
        if let (Some(l3), false) = (first_3d_line, has_use3d) {
            diagnostics.push(DrplDiagnostic {
                line: l3,
                message: format!(
                    "Missing use3d(): \"{first_3d_name}\" works best after initializing use3d(...) at top of the block."
                ),
                severity: "warning",
            });
        }
        if let (Some(l2), false) = (first_2d_line, has_use2d) {
            diagnostics.push(DrplDiagnostic {
                line: l2,
                message: format!(
                    "Missing use2d(): \"{first_2d_name}\" works best after initializing use2d(...) at top of the block."
                ),
                severity: "warning",
            });
        }
    }

    // Compile-once regexes for line lowering
    static HEADER_IGNORE_RE: OnceLock<Regex> = OnceLock::new();
    static MODIFIERS_RE: OnceLock<Regex> = OnceLock::new();
    static CONSOLE_WRITELINE_RE: OnceLock<Regex> = OnceLock::new();
    static SYSTEM_OUT_RE: OnceLock<Regex> = OnceLock::new();
    static NEW_LIST_RE: OnceLock<Regex> = OnceLock::new();
    static NEW_DICT_RE: OnceLock<Regex> = OnceLock::new();
    static TRUE_RE: OnceLock<Regex> = OnceLock::new();
    static FALSE_RE: OnceLock<Regex> = OnceLock::new();
    static NONE_RE: OnceLock<Regex> = OnceLock::new();
    static HOOK_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static CLASS_RE: OnceLock<Regex> = OnceLock::new();
    static FN_DECL_RE: OnceLock<Regex> = OnceLock::new();
    static PARAM_TYPE_RE: OnceLock<Regex> = OnceLock::new();
    static ELIF_RE: OnceLock<Regex> = OnceLock::new();
    static ELSE_RE: OnceLock<Regex> = OnceLock::new();
    static IF_RE: OnceLock<Regex> = OnceLock::new();
    static RANGE_RE: OnceLock<Regex> = OnceLock::new();
    static FOR_IN_RE: OnceLock<Regex> = OnceLock::new();
    static WHILE_RE: OnceLock<Regex> = OnceLock::new();
    static REPEAT_RE: OnceLock<Regex> = OnceLock::new();
    static FIELD_DECL_RE: OnceLock<Regex> = OnceLock::new();
    static VAR_DECL_RE: OnceLock<Regex> = OnceLock::new();
    static SELF_DOT_RE: OnceLock<Regex> = OnceLock::new();

    let header_ignore_re = HEADER_IGNORE_RE
        .get_or_init(|| Regex::new(r"^(?i)(?:package|import|using|#include|namespace)\b").unwrap());
    let modifiers_re = MODIFIERS_RE.get_or_init(|| {
        Regex::new(r"^(?:(?:public|private|protected|internal|static|final|readonly|virtual|override|abstract|sealed|inline|constexpr)\s+)+").unwrap()
    });
    let cw_re = CONSOLE_WRITELINE_RE.get_or_init(|| Regex::new(r"\bConsole\.WriteLine\s*\(").unwrap());
    let sout_re = SYSTEM_OUT_RE.get_or_init(|| Regex::new(r"\bSystem\.out\.println\s*\(").unwrap());
    let new_list_re = NEW_LIST_RE
        .get_or_init(|| Regex::new(r"\bnew\s+(?:List|ArrayList|Vector|std::vector)\s*(?:<[^>]*>)?\s*\(\s*\)").unwrap());
    let new_dict_re = NEW_DICT_RE
        .get_or_init(|| Regex::new(r"\bnew\s+(?:Dictionary|HashMap|Map|std::map)\s*(?:<[^>]*>)?\s*\(\s*\)").unwrap());
    let true_re = TRUE_RE.get_or_init(|| Regex::new(r"\bTrue\b").unwrap());
    let false_re = FALSE_RE.get_or_init(|| Regex::new(r"\bFalse\b").unwrap());
    let none_re = NONE_RE.get_or_init(|| Regex::new(r"\bNone\b").unwrap());
    let hook_line_re = HOOK_LINE_RE.get_or_init(|| {
        Regex::new(r"^(?i)(started\?|frame\?|update\?|render\?|key_pressed\?|clicked\?|timer_tick\?|collided\?)(?:\s*\{([^}]*)\})?\s*$").unwrap()
    });
    let class_re = CLASS_RE.get_or_init(|| {
        Regex::new(r"^(?:class|struct)\s+([a-zA-Z_][a-zA-Z0-9_]*)(?:\s+(?:extends|:)\s+([a-zA-Z_][a-zA-Z0-9_]*))?\s*(?::|\{)?\s*$").unwrap()
    });
    let fn_decl_re = FN_DECL_RE.get_or_init(|| {
        Regex::new(r"^(?:def|fn|func|function|void|int|float|double|bool|boolean|string|str|auto|async\s+def|async\s+function)\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\(([^)]*)\)\s*(?::|\{)?\s*$").unwrap()
    });
    let param_type_re = PARAM_TYPE_RE.get_or_init(|| {
        Regex::new(r"^(?:int|float|double|bool|boolean|string|str|let|var|auto|final)\s+").unwrap()
    });
    let elif_re = ELIF_RE
        .get_or_init(|| Regex::new(r"^(?:\}\s*)?(?:elif|else\s+if)\s+(.+?)\s*(?::|\{|then)?\s*$").unwrap());
    let else_re = ELSE_RE.get_or_init(|| Regex::new(r"^(?:\}\s*)?else\s*(?::|\{)?\s*$").unwrap());
    let if_re = IF_RE.get_or_init(|| Regex::new(r"^if\s+(.+?)\s*(?:then|:|\{)\s*$").unwrap());
    let range_re = RANGE_RE
        .get_or_init(|| Regex::new(r"^for\s+([a-zA-Z_][a-zA-Z0-9_]*)\s+in\s+range\(([^)]+)\)\s*(?::|\{)?\s*$").unwrap());
    let for_in_re = FOR_IN_RE
        .get_or_init(|| Regex::new(r"^for\s+([a-zA-Z_][a-zA-Z0-9_]*)\s+in\s+(.+?)\s*(?::|\{)?\s*$").unwrap());
    let while_re = WHILE_RE.get_or_init(|| Regex::new(r"^while\s+(.+?)\s*(?::|\{)?\s*$").unwrap());
    let repeat_re = REPEAT_RE.get_or_init(|| Regex::new(r"^repeat\s+(.+?)\s*(?::|\{)?\s*$").unwrap());
    let field_decl_re = FIELD_DECL_RE.get_or_init(|| {
        Regex::new(r"^(?:int|float|double|bool|boolean|string|str|vec2|vec3|color|auto|let|var)\s+([a-zA-Z_][a-zA-Z0-9_]*\s*=)").unwrap()
    });
    let var_decl_re = VAR_DECL_RE.get_or_init(|| {
        Regex::new(r"^(?:int|float|double|bool|boolean|string|str|vec2|vec3|color|auto)\s+([a-zA-Z_][a-zA-Z0-9_]*\s*=)").unwrap()
    });
    let self_dot_re = SELF_DOT_RE.get_or_init(|| Regex::new(r"\bself\.").unwrap());

    let mut output_lines: Vec<String> = Vec::new();
    let mut top_level_fns: Vec<String> = Vec::new();
    let mut block_stack: Vec<BlockFrame> = Vec::new();

    for raw in raw_lines.iter() {
        let mut line = raw.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if header_ignore_re.is_match(&line) {
            continue;
        }

        line = modifiers_re.replace(&line, "").into_owned();
        line = cw_re.replace_all(&line, "print(").into_owned();
        line = sout_re.replace_all(&line, "print(").into_owned();
        line = new_list_re.replace_all(&line, "[]").into_owned();
        line = new_dict_re.replace_all(&line, "{}").into_owned();

        line = true_re.replace_all(&line, "true").into_owned();
        line = false_re.replace_all(&line, "false").into_owned();
        line = none_re.replace_all(&line, "null").into_owned();
        line = replace_pythonic_logical_ops(&line);

        if line == "end" {
            let top = block_stack.pop();
            if matches!(top.as_ref().map(|b| b.kind), Some(BlockKind::EplHook)) {
                output_lines.push("});".to_string());
            } else {
                output_lines.push("}".to_string());
            }
            continue;
        }

        if let Some(caps) = hook_line_re.captures(&line) {
            let hook = caps[1].to_lowercase();
            let params = parse_inline_params(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
            block_stack.push(BlockFrame {
                kind: BlockKind::EplHook,
                in_class: false,
            });
            match hook.as_str() {
                "started?" => output_lines.push("rt.onStart(() => {".to_string()),
                "frame?" | "update?" => output_lines.push("rt.onUpdate((dt, time) => {".to_string()),
                "render?" => output_lines.push("rt.onRender((dt, time) => {".to_string()),
                "key_pressed?" => {
                    let key_expr = params.get("key").map(String::as_str).unwrap_or("\"*\"");
                    output_lines.push(format!("rt.onKey({key_expr}, (key) => {{"));
                }
                "clicked?" => {
                    let target_expr = params
                        .get("target")
                        .or_else(|| params.get("name"))
                        .map(String::as_str)
                        .unwrap_or("\"*\"");
                    output_lines.push(format!("rt.onClick({target_expr}, (target) => {{"));
                }
                "timer_tick?" => {
                    let sec = params
                        .get("interval")
                        .or_else(|| params.get("seconds"))
                        .map(String::as_str)
                        .unwrap_or("1");
                    output_lines.push(format!("rt.onTimer({sec}, () => {{"));
                }
                "collided?" => {
                    let a_expr = params
                        .get("a")
                        .or_else(|| params.get("target"))
                        .map(String::as_str)
                        .unwrap_or("\"hero\"");
                    let b_expr = params
                        .get("b")
                        .or_else(|| params.get("with"))
                        .map(String::as_str)
                        .unwrap_or("\"\"");
                    output_lines.push(format!("rt.onCollide({a_expr}, {b_expr}, () => {{"));
                }
                _ => {}
            }
            continue;
        }

        if let Some(caps) = class_re.captures(&line) {
            let uses_brace = line.ends_with('{');
            block_stack.push(BlockFrame {
                kind: if uses_brace { BlockKind::Brace } else { BlockKind::EplControl },
                in_class: true,
            });
            let ext = caps
                .get(2)
                .map(|m| format!(" extends {}", m.as_str()))
                .unwrap_or_default();
            output_lines.push(format!("class {}{} {{", &caps[1], ext));
            continue;
        }

        if let Some(caps) = fn_decl_re.captures(&line) {
            let fn_name = &caps[1];
            let in_cls = block_stack.last().is_some_and(|b| b.in_class);
            let raw_params: Vec<String> = caps[2]
                .split(',')
                .map(|p| param_type_re.replace(p.trim(), "").into_owned())
                .filter(|p| !p.is_empty() && (!in_cls || p != "self"))
                .collect();
            let param_str = raw_params.join(", ");
            let uses_brace = line.ends_with('{');
            let was_top_level = block_stack.is_empty();
            block_stack.push(BlockFrame {
                kind: if uses_brace { BlockKind::Brace } else { BlockKind::EplControl },
                in_class: false,
            });
            if in_cls {
                let method_name = if fn_name == "__init__" {
                    "constructor"
                } else {
                    fn_name
                };
                output_lines.push(format!("{method_name}({param_str}) {{"));
            } else {
                if was_top_level {
                    top_level_fns.push(fn_name.to_string());
                }
                output_lines.push(format!("function {fn_name}({param_str}) {{"));
            }
            continue;
        }

        if let Some(caps) = elif_re.captures(&line) {
            let mut cond = caps[1].trim().to_string();
            if !cond.starts_with('(') || !cond.ends_with(')') {
                cond = format!("({cond})");
            }
            output_lines.push(format!("}} else if {cond} {{"));
            continue;
        }

        if else_re.is_match(&line) {
            output_lines.push("} else {".to_string());
            continue;
        }

        if let Some(caps) = if_re.captures(&line) {
            let mut cond = caps[1].trim().to_string();
            if !cond.starts_with('(') || !cond.ends_with(')') {
                cond = format!("({cond})");
            }
            let uses_brace = line.ends_with('{');
            block_stack.push(BlockFrame {
                kind: if uses_brace { BlockKind::Brace } else { BlockKind::EplControl },
                in_class: false,
            });
            output_lines.push(format!("if {cond} {{"));
            continue;
        }

        if let Some(caps) = range_re.captures(&line) {
            let var_name = &caps[1];
            let range_args: Vec<&str> = caps[2].split(',').map(str::trim).collect();
            let (start, stop) = if range_args.len() >= 2 {
                (range_args[0], range_args[1])
            } else {
                ("0", range_args[0])
            };
            let uses_brace = line.ends_with('{');
            block_stack.push(BlockFrame {
                kind: if uses_brace { BlockKind::Brace } else { BlockKind::EplControl },
                in_class: false,
            });
            output_lines.push(format!(
                "for (let {var_name} = {start}; {var_name} < {stop}; {var_name}++) {{"
            ));
            continue;
        }

        if let Some(caps) = for_in_re.captures(&line) {
            let uses_brace = line.ends_with('{');
            block_stack.push(BlockFrame {
                kind: if uses_brace { BlockKind::Brace } else { BlockKind::EplControl },
                in_class: false,
            });
            output_lines.push(format!("for (const {} of {}) {{", &caps[1], &caps[2]));
            continue;
        }

        if let Some(caps) = while_re.captures(&line) {
            let mut cond = caps[1].trim().to_string();
            if !cond.starts_with('(') || !cond.ends_with(')') {
                cond = format!("({cond})");
            }
            let uses_brace = line.ends_with('{');
            block_stack.push(BlockFrame {
                kind: if uses_brace { BlockKind::Brace } else { BlockKind::EplControl },
                in_class: false,
            });
            output_lines.push(format!("while {cond} {{"));
            continue;
        }

        if let Some(caps) = repeat_re.captures(&line) {
            let uses_brace = line.ends_with('{');
            block_stack.push(BlockFrame {
                kind: if uses_brace { BlockKind::Brace } else { BlockKind::EplControl },
                in_class: false,
            });
            output_lines.push(format!(
                "for (let __rep = 0; __rep < ({}); __rep++) {{",
                &caps[1]
            ));
            continue;
        }

        let in_cls_directly = block_stack.last().is_some_and(|b| b.in_class);
        if in_cls_directly {
            line = field_decl_re.replace(&line, "$1").into_owned();
        } else {
            line = var_decl_re.replace(&line, "let $1").into_owned();
        }

        let open_braces = line.matches('{').count();
        let close_braces = line.matches('}').count();
        if open_braces > close_braces {
            for _ in 0..(open_braces - close_braces) {
                block_stack.push(BlockFrame {
                    kind: BlockKind::Brace,
                    in_class: false,
                });
            }
        } else if close_braces > open_braces {
            for _ in 0..(close_braces - open_braces) {
                if !block_stack.is_empty() {
                    block_stack.pop();
                }
            }
        }

        if block_stack.iter().any(|b| b.in_class) {
            line = self_dot_re.replace_all(&line, "this.").into_owned();
        }

        line = transform_drpl_calls(&line);
        output_lines.push(line);
    }

    if !block_stack.is_empty() {
        diagnostics.push(DrplDiagnostic {
            line: raw_lines.len(),
            message: format!(
                "{} unclosed block(s) — check missing '}}' or 'end'.",
                block_stack.len()
            ),
            severity: "warning",
        });
        while let Some(top) = block_stack.pop() {
            output_lines.push(if matches!(top.kind, BlockKind::EplHook) {
                "});".to_string()
            } else {
                "}".to_string()
            });
        }
    }

    for fn_name in &top_level_fns {
        output_lines.push(format!(
            "if (typeof {fn_name} === \"function\") rt.registerFn(\"{fn_name}\", {fn_name});"
        ));
    }

    let final_js = unmask_strings(&output_lines.join("\n"), &strings);
    if let Some(err_msg) = validate_basic_js_syntax(&final_js) {
        diagnostics.push(DrplDiagnostic {
            line: 1,
            message: format!("DRPL syntax error: {err_msg}"),
            severity: "error",
        });
    }

    DrplTranspileResult {
        js_code: final_js,
        diagnostics,
    }
}
