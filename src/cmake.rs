//! Edits `main/CMakeLists.txt` so the `main` component declares the driver
//! components a peripheral card needs (e.g. `esp_driver_i2c`).
//!
//! ESP-IDF v5.x splits the old `driver` component into `esp_driver_*`
//! components — the include path stays `driver/xxx.h`, but the compiler only
//! finds it when the component is listed in `REQUIRES` / `PRIV_REQUIRES` of
//! `idf_component_register(...)`. This module does that edit textually while
//! preserving the user's formatting and comments.

pub const CMAKE_FILE: &str = "main/CMakeLists.txt";
const REGISTER: &str = "idf_component_register";

/// Multi-value keywords of `idf_component_register`; every other token in a
/// requirement list is a component name. (Component names are lowercase, so
/// an all-caps unquoted token is treated as a keyword.)
const KEYWORDS: &[&str] = &[
    "SRCS",
    "SRC_DIRS",
    "EXCLUDE_SRCS",
    "INCLUDE_DIRS",
    "PRIV_INCLUDE_DIRS",
    "LDFRAGMENTS",
    "REQUIRES",
    "PRIV_REQUIRES",
    "REQUIRED_IDF_TARGETS",
    "EMBED_FILES",
    "EMBED_TXTFILES",
    "KCONFIG",
    "KCONFIG_PROJBUILD",
    "WHOLE_ARCHIVE",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmakeUpdate {
    pub content: String,
    pub added: Vec<String>,
    pub already: Vec<String>,
}

#[derive(Debug)]
struct Token {
    end: usize,
    value: String,
    quoted: bool,
}

/// Union of the components listed in `REQUIRES` / `PRIV_REQUIRES`
/// (declaration order, duplicates removed).
pub fn declared_requirements(content: &str) -> Vec<String> {
    let Ok((open, close)) = find_register_call(content) else {
        return Vec::new();
    };
    let tokens = tokenize(content, open + 1, close);
    let mut out: Vec<String> = Vec::new();
    for name in requirement_names(&tokens) {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Adds `components` to the `idf_component_register` call: appended to the
/// existing `PRIV_REQUIRES` list if present, else to `REQUIRES`, else a new
/// `PRIV_REQUIRES` clause is inserted before the closing parenthesis.
pub fn add_requirements(content: &str, components: &[String]) -> Result<CmakeUpdate, String> {
    let (open, close) = find_register_call(content)?;
    let tokens = tokenize(content, open + 1, close);

    let existing = requirement_names(&tokens);
    let mut added: Vec<String> = Vec::new();
    let mut already: Vec<String> = Vec::new();
    for c in components {
        if existing.iter().any(|n| n == c) {
            if !already.contains(c) {
                already.push(c.clone());
            }
        } else if !added.contains(c) {
            added.push(c.clone());
        }
    }
    if added.is_empty() {
        return Ok(CmakeUpdate { content: content.to_string(), added, already });
    }

    let joined = added.join(" ");
    let new_content = match requirement_anchor(&tokens) {
        Some(anchor) => {
            // append right after the last token of the chosen list
            let mut s = String::with_capacity(content.len() + joined.len() + 1);
            s.push_str(&content[..anchor]);
            s.push(' ');
            s.push_str(&joined);
            s.push_str(&content[anchor..]);
            s
        }
        None => {
            // no REQUIRES / PRIV_REQUIRES yet: insert a new clause before ')'
            let before = &content[..close];
            let after = &content[close..];
            let mut s = String::with_capacity(content.len() + joined.len() + 24);
            s.push_str(before);
            if before.ends_with('\n') {
                s.push_str("    PRIV_REQUIRES ");
                s.push_str(&joined);
                s.push('\n');
            } else {
                if before.chars().last().is_some_and(|c| !c.is_whitespace()) {
                    s.push(' ');
                }
                s.push_str("PRIV_REQUIRES ");
                s.push_str(&joined);
            }
            s.push_str(after);
            s
        }
    };

    Ok(CmakeUpdate { content: new_content, added, already })
}

/// Names in `REQUIRES` / `PRIV_REQUIRES` lists, in order.
fn requirement_names(tokens: &[Token]) -> Vec<String> {
    #[derive(PartialEq)]
    enum Active {
        None,
        Req,
        Priv,
    }
    let mut active = Active::None;
    let mut names = Vec::new();
    for t in tokens {
        if !t.quoted && KEYWORDS.contains(&t.value.to_ascii_uppercase().as_str()) {
            active = match t.value.to_ascii_uppercase().as_str() {
                "REQUIRES" => Active::Req,
                "PRIV_REQUIRES" => Active::Priv,
                _ => Active::None,
            };
            continue;
        }
        if active != Active::None && !t.value.is_empty() {
            names.push(t.value.clone());
        }
    }
    names
}

/// Byte offset just after the last token of `PRIV_REQUIRES` (preferred) or
/// `REQUIRES`; falls back to the keyword itself when the list is empty.
fn requirement_anchor(tokens: &[Token]) -> Option<usize> {
    let mut priv_anchor: Option<usize> = None;
    let mut req_anchor: Option<usize> = None;
    #[derive(PartialEq)]
    enum Active {
        None,
        Req,
        Priv,
    }
    let mut active = Active::None;
    for t in tokens {
        if !t.quoted && KEYWORDS.contains(&t.value.to_ascii_uppercase().as_str()) {
            match t.value.to_ascii_uppercase().as_str() {
                "REQUIRES" => {
                    active = Active::Req;
                    req_anchor = Some(t.end);
                }
                "PRIV_REQUIRES" => {
                    active = Active::Priv;
                    priv_anchor = Some(t.end);
                }
                _ => active = Active::None,
            }
            continue;
        }
        match active {
            Active::Req => req_anchor = Some(t.end),
            Active::Priv => priv_anchor = Some(t.end),
            Active::None => {}
        }
    }
    priv_anchor.or(req_anchor)
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Locates the `idf_component_register(...)` call and returns the byte
/// offsets of its opening and closing parentheses.
fn find_register_call(content: &str) -> Result<(usize, usize), String> {
    let bytes = content.as_bytes();
    let mut search = 0;
    while let Some(rel) = content[search..].find(REGISTER) {
        let idx = search + rel;
        // a `#` earlier on the same line means the occurrence is commented out
        let line_start = content[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let in_comment = content[line_start..idx].contains('#');
        let prev_ok = !in_comment && (idx == 0 || !is_ident(bytes[idx - 1]));
        let mut j = idx + REGISTER.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if prev_ok && j < bytes.len() && bytes[j] == b'(' {
            let open = j;
            let mut depth = 0usize;
            let mut in_str = false;
            let mut in_comment = false;
            let mut k = open;
            while k < bytes.len() {
                let c = bytes[k];
                if in_comment {
                    if c == b'\n' {
                        in_comment = false;
                    }
                    k += 1;
                    continue;
                }
                if in_str {
                    if c == b'\\' {
                        k += 2;
                        continue;
                    }
                    if c == b'"' {
                        in_str = false;
                    }
                    k += 1;
                    continue;
                }
                match c {
                    b'#' => in_comment = true,
                    b'"' => in_str = true,
                    b'(' => depth += 1,
                    b')' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Ok((open, k));
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
            return Err("main/CMakeLists.txt 中的 idf_component_register(...) 括号不匹配。".into());
        }
        search = idx + REGISTER.len();
    }
    Err("main/CMakeLists.txt 里没有找到 idf_component_register(...) 调用。".into())
}

fn tokenize(content: &str, from: usize, to: usize) -> Vec<Token> {
    let bytes = content.as_bytes();
    let mut tokens = Vec::new();
    let mut i = from;
    while i < to {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < to && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'"' {
            i += 1;
            let mut val = String::new();
            while i < to {
                let c = bytes[i];
                if c == b'\\' && i + 1 < to {
                    val.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                if c == b'"' {
                    i += 1;
                    break;
                }
                let ch = content[i..].chars().next().unwrap_or('\u{fffd}');
                val.push(ch);
                i += ch.len_utf8();
            }
            tokens.push(Token { end: i, value: val, quoted: true });
            continue;
        }
        if b == b'(' || b == b')' {
            // stray grouping paren: skip
            i += 1;
            continue;
        }
        let start = i;
        while i < to {
            let c = bytes[i];
            if c.is_ascii_whitespace() || c == b'"' || c == b'#' || c == b'(' || c == b')' {
                break;
            }
            i += 1;
        }
        if i > start {
            tokens.push(Token { end: i, value: content[start..i].to_string(), quoted: false });
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn adds_new_priv_requires_to_single_line() {
        let src = "idf_component_register(SRCS \"main.c\" INCLUDE_DIRS \".\")\n";
        let u = add_requirements(src, &v(&["esp_driver_i2c"])).unwrap();
        assert_eq!(u.added, ["esp_driver_i2c"]);
        assert!(u.already.is_empty());
        assert_eq!(
            u.content,
            "idf_component_register(SRCS \"main.c\" INCLUDE_DIRS \".\" PRIV_REQUIRES esp_driver_i2c)\n"
        );
    }

    #[test]
    fn appends_to_existing_priv_requires() {
        let src = "idf_component_register(\n    SRCS \"main.c\"\n    INCLUDE_DIRS \".\"\n    PRIV_REQUIRES esp_driver_gpio\n)\n";
        let u = add_requirements(src, &v(&["esp_driver_i2c"])).unwrap();
        assert!(u.content.contains("PRIV_REQUIRES esp_driver_gpio esp_driver_i2c\n)"));
        assert!(u.content.ends_with(")\n"));
    }

    #[test]
    fn reuses_requiries_when_only_requiries_present() {
        let src = "idf_component_register(SRCS \"main.c\" REQUIRES esp_driver_gpio INCLUDE_DIRS \".\")";
        let u = add_requirements(src, &v(&["esp_driver_uart"])).unwrap();
        assert!(u.content.contains("REQUIRES esp_driver_gpio esp_driver_uart INCLUDE_DIRS"));
        assert!(!u.content.contains("PRIV_REQUIRES"));
    }

    #[test]
    fn reports_already_declared_without_changing_content() {
        let src = "idf_component_register(SRCS \"main.c\" PRIV_REQUIRES esp_driver_i2c)";
        let u = add_requirements(src, &v(&["esp_driver_i2c"])).unwrap();
        assert!(u.added.is_empty());
        assert_eq!(u.already, ["esp_driver_i2c"]);
        assert_eq!(u.content, src);
    }

    #[test]
    fn recognizes_quoted_names_and_mixed_batches() {
        let src = "idf_component_register(SRCS \"main.c\" REQUIRES \"esp_driver_gpio\")";
        let u = add_requirements(src, &v(&["esp_driver_gpio", "esp_driver_spi"])).unwrap();
        assert_eq!(u.already, ["esp_driver_gpio"]);
        assert_eq!(u.added, ["esp_driver_spi"]);
        assert!(u.content.contains("REQUIRES \"esp_driver_gpio\" esp_driver_spi"));
    }

    #[test]
    fn ignores_keywords_and_names_inside_comments() {
        let src = "# idf_component_register(PRIV_REQUIRES esp_driver_uart)\n\
                   idf_component_register(\n    SRCS \"main.c\"\n    # PRIV_REQUIRES esp_driver_i2c\n    INCLUDE_DIRS \".\"\n)\n";
        let u = add_requirements(src, &v(&["esp_driver_i2c"])).unwrap();
        assert_eq!(u.added, ["esp_driver_i2c"]);
        assert!(u.content.contains("    INCLUDE_DIRS \".\"\n    PRIV_REQUIRES esp_driver_i2c\n)\n"));
    }

    #[test]
    fn multiline_call_without_lists_gets_new_line() {
        let src = "idf_component_register(\n    SRCS \"main.c\"\n    INCLUDE_DIRS \".\"\n)\n";
        let u = add_requirements(src, &v(&["sdmmc", "fatfs"])).unwrap();
        assert!(u.content.ends_with("    INCLUDE_DIRS \".\"\n    PRIV_REQUIRES sdmmc fatfs\n)\n"));
    }

    #[test]
    fn missing_call_is_an_error() {
        assert!(add_requirements("cmake_minimum_required(VERSION 3.16)", &v(&["esp_driver_i2c"])).is_err());
    }

    #[test]
    fn declared_requirements_lists_union() {
        let src = "idf_component_register(SRCS \"main.c\" REQUIRES a esp_driver_gpio PRIV_REQUIRES b esp_driver_gpio)";
        assert_eq!(declared_requirements(src), ["a", "esp_driver_gpio", "b"]);
    }

    #[test]
    fn nested_parens_and_strings_do_not_confuse_scanner() {
        let src = "idf_component_register(SRCS \"main.c\" INCLUDE_DIRS \".\" EMBED_TXTFILES \"a)b.txt\")";
        let u = add_requirements(src, &v(&["esp_driver_i2c"])).unwrap();
        assert!(u.content.starts_with("idf_component_register(SRCS \"main.c\""));
        assert!(u.content.ends_with("EMBED_TXTFILES \"a)b.txt\" PRIV_REQUIRES esp_driver_i2c)"));
    }
}
