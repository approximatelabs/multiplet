//! Ownership of the control database.
//!
//! The node's control database belongs to the `store` crate: its schema, its connection and
//! every statement on its tables. Other crates ask the store through its typed interface.
//!
//! This test verifies that zero SQL statements on the control database's tables exist in
//! any non-test source outside `store`, and that no shipped crate depends on `store`'s
//! `testing` feature.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use syn::visit::Visit;

/// The crate that owns the control database.
const OWNER: &str = "store";
/// The words after which a statement names its table.
const BEFORE_A_TABLE: [&str; 4] = ["FROM", "INTO", "UPDATE", "JOIN"];

fn is_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg") && matches!(&a.meta, syn::Meta::List(l) if l.tokens.to_string().contains("test")))
    })
}

/// The tables the owner's schema creates.
fn tables(owner: &Path) -> Vec<String> {
    let mut found = vec![];
    let mut files = vec![];
    sources(&owner.join("src"), &mut files);
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let mut rest = text.as_str();
        while let Some(at) = rest.find("CREATE TABLE IF NOT EXISTS ") {
            rest = &rest[at + "CREATE TABLE IF NOT EXISTS ".len()..];
            let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            if !name.is_empty() && !found.contains(&name) {
                found.push(name);
            }
        }
    }
    found.sort();
    found
}

/// How many times `text` names one of `tables` as a statement's table.
fn statements(text: &str, tables: &[String]) -> usize {
    let words: Vec<&str> = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
    words.windows(2).filter(|pair| BEFORE_A_TABLE.contains(&pair[0]) && tables.iter().any(|t| t == pair[1])).count()
}

struct Counter<'a> {
    tables: &'a [String],
    count: usize,
}

impl<'ast> Visit<'ast> for Counter<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Mod(i) => &i.attrs,
            syn::Item::Fn(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Const(i) => &i.attrs,
            syn::Item::Static(i) => &i.attrs,
            _ => return syn::visit::visit_item(self, item),
        };
        if !is_test(attrs) {
            syn::visit::visit_item(self, item);
        }
    }
    fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
        if !is_test(&function.attrs) {
            syn::visit::visit_impl_item_fn(self, function);
        }
    }
    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        self.count += statements(&literal.value(), self.tables);
    }
    fn visit_macro(&mut self, call: &'ast syn::Macro) {
        // Only what is inside the macro's string literals: a field called `fleets` is not a table.
        let tokens = call.tokens.to_string();
        let mut inside = false;
        let mut literal = String::new();
        let mut previous = ' ';
        for c in tokens.chars() {
            if c == '"' && previous != '\\' {
                if inside {
                    self.count += statements(&literal, self.tables);
                    literal.clear();
                }
                inside = !inside;
            } else if inside {
                literal.push(c);
            }
            previous = c;
        }
    }
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn only_the_store_writes_sql_on_the_control_database() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let crates = root.join("crates");
    let tables = tables(&crates.join(OWNER));
    assert!(tables.iter().any(|t| t == "fleets") && tables.iter().any(|t| t == "operations"), "the owner's schema was not found: {tables:?}");
    let mut offenders = BTreeMap::new();
    for krate in std::fs::read_dir(&crates).unwrap().flatten() {
        let name = krate.file_name().to_string_lossy().into_owned();
        if name == OWNER || !krate.path().join("src").is_dir() {
            continue;
        }
        let mut files = vec![];
        sources(&krate.path().join("src"), &mut files);
        files.sort();
        let mut counter = Counter { tables: &tables, count: 0 };
        for file in files {
            let before = counter.count;
            let text = std::fs::read_to_string(&file).unwrap();
            match (syn::parse_file(&text), syn::parse_str::<syn::Expr>(&text)) {
                (Ok(parsed), _) => counter.visit_file(&parsed),
                (_, Ok(fragment)) => counter.visit_expr(&fragment),
                (Err(e), _) => panic!("{}: {e}", file.display()),
            }
            if counter.count > before && std::env::var_os("OWNERS_LIST").is_some() {
                println!("{} {}", file.strip_prefix(&crates).unwrap().display(), counter.count - before);
            }
        }
        if counter.count > 0 {
            offenders.insert(name, counter.count);
        }
    }
    assert!(
        offenders.is_empty(),
        "SQL statements on control database tables found outside `{OWNER}`: {offenders:?}"
    );
}

#[test]
fn what_counts_as_a_statement_on_a_table() {
    let tables = vec!["fleets".to_owned(), "operations".to_owned()];
    assert_eq!(statements("SELECT name FROM fleets WHERE name=?", &tables), 1);
    assert_eq!(statements("SELECT 1 FROM fleets f JOIN operations o ON o.fleet=f.name", &tables), 2);
    assert_eq!(statements("UPDATE fleets SET error=NULL", &tables), 1);
    assert_eq!(statements("INSERT OR REPLACE INTO operations VALUES(?)", &tables), 1);
    assert_eq!(statements("the fleets a node holds, FROM memory", &tables), 0);
    assert_eq!(statements("SELECT 1 FROM builds", &tables), 0);
}

/// What a crate's manifest lists under `[dependencies]` (what ships), without what it
/// lists for its tests.
fn shipped_dependencies(krate: &Path) -> String {
    let manifest = std::fs::read_to_string(krate.join("Cargo.toml")).unwrap();
    let mut shipped = String::new();
    let mut inside = false;
    for line in manifest.lines() {
        if line.starts_with('[') {
            inside = line.trim() == "[dependencies]";
        } else if inside {
            shipped.push_str(line);
            shipped.push('\n');
        }
    }
    shipped
}

/// The build keeps the boundary. The store's methods that take SQL are public only under
/// its `testing` feature: a crate may turn that on for its tests, never for what ships,
/// and it is never on by default. The crates that reached SQLite only for this database
/// no longer depend on SQLite at all.
#[test]
fn nothing_that_ships_can_write_sql_on_the_control_database() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let owner = std::fs::read_to_string(crates.join(OWNER).join("Cargo.toml")).unwrap();
    assert!(owner.contains("\ntesting = []\n"), "the store's `testing` feature turns nothing else on");
    assert!(!owner.lines().any(|line| line.trim_start().starts_with("default")), "the store has no default features");
    // A public function of the store that is handed SQL text, hands out the connection, or
    // returns a piece of SQL is declared inside `raw!`, so that only tests can call it.
    let mut files = vec![];
    sources(&crates.join(OWNER).join("src"), &mut files);
    for file in files {
        if file.file_name().is_some_and(|name| name == "testing.rs") {
            continue; // the tests' own door, compiled only with the feature
        }
        let text = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            let Some(declared) = line.trim_start().strip_prefix("pub fn ") else { continue };
            let name = declared.split(['(', '<']).next().unwrap_or_default();
            let mut signature = String::new();
            for part in lines[at..].iter().take(12) {
                signature.push_str(part);
                if part.contains('{') {
                    break;
                }
            }
            let phases = file.file_name().is_some_and(|f| f == "phases.rs");
            let raw = ["sql: &str", "schema: &str", "statement: &str", "&Connection", "rusqlite::Connection"].iter().any(|mark| signature.contains(mark))
                || (phases && signature.contains("-> String"));
            if !raw {
                continue;
            }
            let before = lines[..at].iter().rev().find(|l| !l.trim_start().starts_with("///") && !l.trim_start().starts_with("#[")).copied().unwrap_or_default();
            assert_eq!(before.trim(), "raw! {", "{}: `{name}` takes or returns SQL (or the connection): declare it inside `raw!`", file.display());
        }
    }
    for krate in std::fs::read_dir(&crates).unwrap().flatten() {
        let name = krate.file_name().to_string_lossy().into_owned();
        if name == OWNER || !krate.path().join("Cargo.toml").is_file() {
            continue;
        }
        let shipped = shipped_dependencies(&krate.path());
        let raw = shipped.lines().any(|line| line.contains("multiplet-store") && line.contains("testing"));
        assert!(!raw, "{name} turns on the store's `testing` feature for what it ships: only `[dev-dependencies]` may");
        if ["orchestration", "controller"].contains(&name.as_str()) {
            assert!(!shipped.lines().any(|line| line.starts_with("rusqlite")), "{name} depends on SQLite again: it asks the store");
        }
    }
}
