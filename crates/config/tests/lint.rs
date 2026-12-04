//! SR-02's build lint: configuration is read through the store and nowhere else.
//!
//! Every product source file under `crates/*/src` is parsed (syn), test modules
//! skipped, and two things are refused:
//!
//! 1. An environment read (`std::env::var`, `var_os`, `vars`, `vars_os`, however
//!    imported) that is not of an allowed variable: the CLI's credentials and endpoint,
//!    and what the operating system or a parent process hands a process. A read whose
//!    name is not a literal must be in a file that hands the environment on whole.
//! 2. A read of a platform.json value the store owns: an index, method call or function
//!    call whose key is a top-level platform key the store imported (a one-segment
//!    legacy path, or an imported section). The platform file's loaders strip these too
//!    (`multiplet_config::bootstrap`), so such a read could only ever see nothing.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use syn::visit::Visit;

/// Variables a process may read: CLI credentials and endpoint, OS and terminal
/// conventions, and handoffs from the process that started it.
const ENV_ALLOWED: &[&str] = &[
    // CLI and credentials (not tunables: US-25)
    "MULTIPLET_ENDPOINT", "MULTIPLET_TOKEN_FILE", "MULTIPLET_CONFIG_DIR", "XDG_CONFIG_HOME",
    "FLEET_STATE", "FLEET_URL", "FLEET_TOKEN_FILE", "CREDENTIALS_DIRECTORY",
    "USER", "HOME",
    // the operating system and terminal
    "PATH", "TMPDIR", "TEMP", "TMP", "XDG_RUNTIME_DIR", "COLUMNS", "TERM", "NO_COLOR", "FORCE_COLOR",
    "LC_ALL", "LC_CTYPE", "LANG", "SSL_CERT_FILE", "SSL_CERT_DIR", "REQUEST_METHOD", "SOURCE_DATE_EPOCH",
    // Host proxy conventions used by the shared HTTP transport.
    "no_proxy", "NO_PROXY",
    // the release tool on its build host: build inputs and the invoking user, not node tunables
    "CARGO_TARGET_DIR", "AFFORDANCE_REPOSITORY", "SUDO_USER", "MULTIPLET_STAGE_GIT_CHECKOUT",
    // handoffs from a parent process
    "MULTIPLET_EGRESS_POLICY", "MULTIPLET_EGRESS_CAPTURE_CONTENT", "MULTIPLET_EGRESS_FLEET", "MULTIPLET_EGRESS_RECORD_DIR",
    "MULTIPLET_EGRESS_SOURCE_IP", "MULTIPLET_OWNED_LAUNCH", "MULTIPLET_NODE_HOSTNAME",
];

/// Files that hand the environment on whole (proxies, credentials, locale, a child's
/// environment), so their reads have no literal name.
const ENV_WHOLE: &[&str] = &[
    "harness/src/system.rs", "harness/src/host.rs", "harness/src/http_client.rs",
    "hostbase/src/system.rs", "network/src/native_proxy.rs",
    "kernel/src/fetch.rs", "resources/src/vms/system.rs", "disk/src/images.rs", "archive/src/reader.rs", "resources/src/vms/guest.rs",
    "harness/src/bin/launcher.rs", "hostmisc/src/bin/launcher.rs",
    "network/src/effects.rs",
];

const ENV_FNS: &[&str] = &["var", "var_os", "vars", "vars_os"];

struct Lint<'a> {
    file: &'a str,
    banned: &'a HashSet<String>,
    imports: HashMap<String, Vec<String>>,
    problems: Vec<String>,
}

fn is_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg") && matches!(&a.meta, syn::Meta::List(l) if l.tokens.to_string().contains("test")))
    })
}

impl Lint<'_> {
    fn literal<'e>(&self, expr: &'e syn::Expr) -> Option<String> {
        match expr {
            syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Some(s.value()),
            syn::Expr::Reference(r) => self.literal(&r.expr),
            _ => None,
        }
    }
    fn key(&mut self, expr: &syn::Expr, at: &str) {
        if let Some(key) = self.literal(expr).filter(|k| self.banned.contains(k)) {
            self.problems.push(format!("{}: {at} reads platform key {key:?}, which the config store owns", self.file));
        }
    }
    /// The full path a call names, through the file's `use` items.
    fn resolve(&self, path: &syn::Path) -> Vec<String> {
        let mut segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        if let Some(full) = segments.first().and_then(|first| self.imports.get(first)) {
            segments.splice(0..1, full.iter().cloned());
        }
        segments
    }
}

fn use_paths(tree: &syn::UseTree, prefix: &mut Vec<String>, out: &mut HashMap<String, Vec<String>>) {
    match tree {
        syn::UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            use_paths(&p.tree, prefix, out);
            prefix.pop();
        }
        syn::UseTree::Name(n) if n.ident == "self" => drop(out.insert(prefix.last().cloned().unwrap_or_default(), prefix.clone())),
        syn::UseTree::Name(n) => drop(out.insert(n.ident.to_string(), [prefix.clone(), vec![n.ident.to_string()]].concat())),
        syn::UseTree::Rename(r) => drop(out.insert(r.rename.to_string(), [prefix.clone(), vec![r.ident.to_string()]].concat())),
        syn::UseTree::Group(g) => g.items.iter().for_each(|t| use_paths(t, prefix, out)),
        syn::UseTree::Glob(_) => {}
    }
}

impl<'ast> Visit<'ast> for Lint<'_> {
    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        use_paths(&u.tree, &mut vec![], &mut self.imports);
    }
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        if !is_test(&m.attrs) {
            syn::visit::visit_item_mod(self, m);
        }
    }
    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        if !is_test(&f.attrs) {
            syn::visit::visit_item_fn(self, f);
        }
    }
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(p) = &*call.func {
            let path = self.resolve(&p.path);
            let n = path.len();
            let env_read = n >= 2 && path[n - 2] == "env" && ENV_FNS.contains(&path[n - 1].as_str())
                && (n == 2 || path[0] == "std");
            if env_read {
                match call.args.first().and_then(|a| self.literal(a)) {
                    Some(name) if ENV_ALLOWED.contains(&name.as_str()) => {}
                    Some(name) => self.problems.push(format!("{}: reads environment variable {name}: make it a config store key", self.file)),
                    None if ENV_WHOLE.contains(&self.file) => {}
                    None => self.problems.push(format!("{}: reads the environment by a computed name", self.file)),
                }
            }
        }
        for arg in &call.args {
            self.key(arg, "a call");
        }
        syn::visit::visit_expr_call(self, call);
    }
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        // `Config::legacy(section)` is the store's own view under the old names.
        for arg in call.args.iter().filter(|_| call.method != "legacy") {
            self.key(arg, &format!(".{}()", call.method));
        }
        syn::visit::visit_expr_method_call(self, call);
    }
    fn visit_expr_index(&mut self, index: &'ast syn::ExprIndex) {
        self.key(&index.index, "an index");
        syn::visit::visit_expr_index(self, index);
    }
}

fn banned() -> HashSet<String> {
    let single = multiplet_config::KEYS.iter().flat_map(|k| k.legacy.iter()).map(|(p, _)| *p).filter(|p| !p.contains('.'));
    // A fleet spec has a diskQuota of its own, and organizations and /info have limits:
    // those names alone say nothing.
    let sections = multiplet_config::IMPORTED_SECTIONS.iter().copied().filter(|s| !["diskQuota", "limits"].contains(s));
    single.chain(sections).map(String::from).collect()
}

fn lint_source(file: &str, text: &str, banned: &HashSet<String>) -> Vec<String> {
    let mut lint = Lint { file, banned, imports: HashMap::new(), problems: vec![] };
    match (syn::parse_file(text), syn::parse_str::<syn::Expr>(text)) {
        (Ok(parsed), _) => lint.visit_file(&parsed),
        (_, Ok(fragment)) => lint.visit_expr(&fragment), // a file another one include!s
        (Err(e), _) => return vec![format!("{file}: does not parse: {e}")],
    }
    lint.problems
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
fn configuration_is_read_only_through_the_store() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let banned = banned();
    let mut problems = vec![];
    for krate in std::fs::read_dir(crates).unwrap().flatten() {
        let (src, mut files) = (krate.path().join("src"), vec![]);
        if krate.file_name() == "config" || !src.is_dir() {
            continue;
        }
        sources(&src, &mut files);
        for file in files {
            let name = file.strip_prefix(crates).unwrap().to_string_lossy().into_owned();
            problems.extend(lint_source(&name, &std::fs::read_to_string(&file).unwrap(), &banned));
        }
    }
    assert!(problems.is_empty(), "configuration read outside the store:\n{}", problems.join("\n"));
}

#[test]
fn the_lint_fails_on_a_planted_platform_read_and_env_read() {
    let banned = banned();
    let planted = r#"
        use std::env;
        fn reserve(platform: &serde_json::Value) -> u64 {
            platform.get("hostReserveMiB").and_then(|v| v.as_u64()).unwrap_or(16384)
        }
        fn overhead(config: &serde_json::Value) -> i64 { config["vmOverheadMiB"].as_i64().unwrap() }
        fn burst(config: &Value) -> Option<&Value> { dict_get(config, "memoryAdmission") }
        fn period() -> Option<String> { env::var("MULTIPLET_ADMISSION_PERIOD_S").ok() }
        fn poll() -> bool { std::env::var_os("MULTIPLET_ADMISSION_GRANT_POLL_S").is_some() }
    "#;
    let problems = lint_source("planted.rs", planted, &banned);
    assert_eq!(problems.len(), 5, "{problems:#?}");
    // Allowed reads, and a test module, pass.
    let fine = r#"
        fn token() -> Option<String> { std::env::var("MULTIPLET_TOKEN_FILE").ok() }
        fn root(platform: &Value) -> Option<&Value> { platform.get("controlRoot") }
        #[cfg(test)] mod tests { fn f() { std::env::var("ANYTHING").ok(); } }
    "#;
    assert_eq!(lint_source("fine.rs", fine, &banned), Vec::<String>::new());
}
