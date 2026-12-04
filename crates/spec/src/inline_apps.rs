//! The import grammar of fleet-local TSX apps (`spec.apps`).
//!
//! Imports name another inline file or `@affordance/<path>` in the Affordance library the
//! node has installed. Resolving library paths is the node's job.
use crate::errors::{quoted, spec, Error, Result};
use serde_json::{Map, Value};
use std::sync::LazyLock;

// Skip quoted text and comments before inspecting static file imports. Only their path
// spans are rewritten; binding syntax and lexical scopes stay owned by Affordance. Paths
// deliberately have no escape syntax.
const TOKENS: &str = "//[^\\n]*|/\\*[\\s\\S]*?\\*/|\"(?:\\\\[\\s\\S]|[^\"\\\\])*\"|\\'(?:\\\\[\\s\\S]|[^\\'\\\\])*\\'|`(?:\\\\[\\s\\S]|[^`\\\\])*`|\\bimport\\b";
const IMPORT: &str = "\\s*(?:(?:[A-Za-z_$][A-Za-z0-9_$]*(?:\\s*,\\s*\\{\\s*(?:[A-Za-z_$][A-Za-z0-9_$]*(?:\\s+as\\s+[A-Za-z_$][A-Za-z0-9_$]*)?(?:\\s*,\\s*[A-Za-z_$][A-Za-z0-9_$]*(?:\\s+as\\s+[A-Za-z_$][A-Za-z0-9_$]*)?)*\\s*,?)?\\s*\\})?|\\{\\s*(?:[A-Za-z_$][A-Za-z0-9_$]*(?:\\s+as\\s+[A-Za-z_$][A-Za-z0-9_$]*)?(?:\\s*,\\s*[A-Za-z_$][A-Za-z0-9_$]*(?:\\s+as\\s+[A-Za-z_$][A-Za-z0-9_$]*)?)*\\s*,?)?\\s*\\})\\s+from\\s*)?([\"'])([^\"'\\r\\n\\\\]+)\\1\\s*;?";

static TOK: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&TOKENS.replace(r"\bimport\b", "import")).unwrap());
static PATH: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(&format!("^(?:{})", IMPORT.replace(r"\s", r"[\s\x1c-\x1f]"))).unwrap());
static WORD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\p{L}\p{N}_]$").unwrap());

/// One static import: its path's span in the source (in characters), whether it names the
/// library, and the file it resolves to.
#[derive(Clone, Debug, PartialEq)]
pub struct Import {
    pub start: usize,
    pub end: usize,
    pub library: bool,
    pub target: String,
}

/// `{file name: text}` of an inline app: `app.tsx` is its `code`, then its `files`.
pub fn sources(app: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("app.tsx".into(), app.get("code").cloned().unwrap_or(Value::Null));
    if let Some(Value::Object(files)) = app.get("files") {
        out.extend(files.clone());
    }
    out
}

pub fn imports(text: &str, filename: &str, files: &Map<String, Value>) -> Result<Vec<Import>> {
    import_spans(text, filename, |name| files.contains_key(name), |part| part.chars().count())
}

fn import_spans(text: &str, filename: &str, exists: impl Fn(&str) -> bool, mut count: impl FnMut(&str) -> usize) -> Result<Vec<Import>> {
    let word = |c: char| WORD.is_match(c.encode_utf8(&mut [0; 4]));
    let (mut previous_byte, mut previous_char) = (0, 0);
    let mut out = Vec::new();
    for token in TOK.find_iter(text) {
        if token.as_str() != "import"
            || text[..token.start()].chars().next_back().is_some_and(word)
            || text[token.end()..].chars().next().is_some_and(word)
        {
            continue;
        }
        let rest = &text[token.end()..];
        let Some(caps) = PATH.captures(rest).map_err(|e| Error::new("InvalidValue", e.to_string()))? else {
            return Err(spec(format!("{filename}: use a static file import, such as import {{ helper }} from \"./file.tsx\" or \"@affordance/path.tsx\"")));
        };
        let m = caps.get(2).unwrap();
        let value = m.as_str();
        let byte = token.end() + m.start();
        let start = previous_char + count(&text[previous_byte..byte]);
        let end = start + count(value);
        previous_byte = byte + value.len();
        previous_char = end;
        let relative = value.strip_prefix("@affordance/");
        let library = relative.is_some();
        let rel = relative.unwrap_or(value);
        if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || !(rel.ends_with(".tsx") || rel.ends_with(".tss")) {
            return Err(spec(format!("{filename}: invalid import {}", quoted(value))));
        }
        let target = import_target(filename, rel, library);
        if target == ".." || target.starts_with("../") {
            return Err(spec(format!("{filename}: import escapes the application: {}", quoted(value))));
        }
        if !library && !exists(&target) {
            return Err(spec(format!("{filename}: import {} is missing from inline files", quoted(value))));
        }
        out.push(Import { start, end, library, target });
    }
    Ok(out)
}

/// `normpath(join(dirname(filename), path))` for a file import; `path` itself for the library.
fn import_target(filename: &str, path: &str, library: bool) -> String {
    let mut joined = String::new();
    if !library {
        if let Some(pos) = filename.rfind('/') {
            joined.push_str(&filename[..=pos]);
        }
    }
    joined.push_str(path);
    let rooted = joined.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if parts.last().is_some_and(|p| *p != "..") {
                parts.pop();
                continue;
            }
            if rooted {
                continue;
            }
        }
        parts.push(part);
    }
    let mut normalized = String::new();
    if rooted {
        normalized.push('/');
        if joined.starts_with("//") && !joined.starts_with("///") {
            normalized.push('/');
        }
    }
    normalized.push_str(&parts.join("/"));
    if normalized.is_empty() {
        normalized.push('.');
    }
    normalized
}

/// A spec error when an inline app's `.tsx` file has an import that is not static, escapes
/// the application or names a file it does not have.
pub fn validate(app: &Value) -> Result<()> {
    let mut files = indexmap::IndexMap::from([("app.tsx", app["code"].as_str())]);
    for (name, source) in app["files"].as_object().into_iter().flatten() {
        files.insert(name, source.as_str());
    }
    for (&name, &source) in &files {
        if name.ends_with(".tsx") {
            let text = source.ok_or_else(|| Error::new("InvalidType", format!("{name}: an inline file is text")))?;
            import_spans(text, name, |target| files.contains_key(target), |part| part.chars().count())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_offset_work() {
        let mut scanned = 0;
        let text = r#"import "./helper.tsx";"#.repeat(10_000);
        let spans = import_spans(&text, "app.tsx", |target| target == "helper.tsx", |part| {
            scanned += part.len();
            part.chars().count()
        })
        .unwrap();
        assert_eq!(spans.len(), 10_000);
        assert_eq!((spans[0].start, spans[0].end), (8, 20));
        assert_eq!((spans[9_999].start, spans[9_999].end), (219_986, 219_998));
        assert!(scanned <= 220_000, "examined {scanned} source bytes for offsets");
    }
}
