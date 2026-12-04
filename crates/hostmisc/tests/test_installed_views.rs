//! App views are served from a path stable across releases with the same content.
//!
//! Recovery images are keyed by the root view's real path, so repointing the release link
//! to a new release with byte-identical views must keep the same views path to avoid
//! unnecessary journal replay on resume.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use harness::{doc::NodeConfig, runtime_inputs};
use serde_json::{json, Map, Value as Json};

type Object = Map<String, Json>;

const SESSION: &str = "export function Main() { return 'session'; }";

fn release(root: &str, name: &str, session: &str) -> String {
    let views = format!("{root}/releases/{name}/runtime/views");
    fs::create_dir_all(format!("{views}/multiplet")).unwrap();
    fs::write(format!("{views}/multiplet/session.tsx"), session).unwrap();
    fs::write(format!("{views}/multiplet/channels.tsx"), "export function Hub() { return 'hub'; }").unwrap();
    fs::create_dir(format!("{views}/lib")).unwrap();
    fs::write(format!("{views}/lib/tool.tsx"), "export const tool = 1;").unwrap();
    views
}

struct Views {
    temp: Temp,
    root: String,
    host: String,
    app: String, // the release symlink a deploy repoints
}

impl Views {
    fn new() -> Views {
        let temp = Temp::new();
        let root = temp.1.display().to_string();
        Views { host: format!("{root}/host"), app: format!("{root}/app"), root, temp }
    }
    fn switch(&self, name: &str) {
        if Path::new(&self.app).is_symlink() {
            fs::remove_file(&self.app).unwrap();
        }
        std::os::unix::fs::symlink(format!("{}/releases/{name}", self.root), &self.app).unwrap();
    }
    fn config(&self) -> Object {
        let config = json!({"appView": format!("{}/runtime/views/multiplet/session.tsx", self.app), "hostRoot": self.host});
        config.as_object().unwrap().clone()
    }
    fn installed(&self, config: &Object) -> Object {
        installed(config, Some(Path::new(&self.host)))
    }
}

fn installed(config: &Object, host: Option<&Path>) -> Object {
    let config: NodeConfig = serde_json::from_value(Json::Object(config.clone())).unwrap();
    let result = runtime_inputs::installed_views(&config, host).unwrap();
    serde_json::to_value(&result).unwrap().as_object().unwrap().clone()
}

fn view(config: &Object) -> String {
    config.get("appView").unwrap().as_str().unwrap().to_string()
}

#[test]
fn test_a_deploy_with_the_same_views_keeps_the_view_path() {

    let v = Views::new();
    release(&v.root, "one", SESSION);
    release(&v.root, "two", SESSION);
    v.switch("one");
    let before = v.installed(&v.config());
    v.switch("two");
    let after = v.installed(&v.config());
    assert_eq!(view(&before), view(&after));
    let path = view(&after);
    assert!(path.starts_with(&format!("{}/app-views/", v.host)));
    // The real path Affordance canonicalizes names no release.
    assert!(!fs::canonicalize(&path).unwrap().to_string_lossy().contains("releases"));
    assert_eq!(fs::read_to_string(&path).unwrap(), SESSION);
    // Imports and siblings resolve within the copy (the channel hub, ../lib), and the
    // views root (inline apps' library) is the copy's own views directory.
    let folder = Path::new(&path).parent().unwrap();
    assert!(folder.join("channels.tsx").is_file());
    assert!(folder.parent().unwrap().join("lib/tool.tsx").is_file());
    assert_eq!(runtime_inputs::views_root(Path::new(&path)).unwrap(), folder.parent().unwrap());
    let _ = &v.temp;
}

#[test]
fn test_changed_views_get_another_path() {
    let v = Views::new();
    release(&v.root, "one", SESSION);
    release(&v.root, "two", "export function Main() { return 'changed'; }");
    v.switch("one");
    let before = v.installed(&v.config());
    v.switch("two");
    let after = v.installed(&v.config());
    assert_ne!(view(&before), view(&after));
    assert_eq!(fs::read_to_string(view(&after)).unwrap(), "export function Main() { return 'changed'; }");
    assert_eq!(fs::read_to_string(view(&before)).unwrap(), SESSION);
}

#[test]
fn test_node_apps_in_the_views_tree_move_and_others_stay() {
    let v = Views::new();
    release(&v.root, "one", SESSION);
    v.switch("one");
    let outside = format!("{}/elsewhere/app.tsx", v.root);
    fs::create_dir(Path::new(&outside).parent().unwrap()).unwrap();
    fs::write(&outside, "export function Main() { return 1; }").unwrap();
    let mut config = v.config();
    config.insert(
        "apps".into(),
        json!({
            "hub": {"view": format!("{}/runtime/views/multiplet/channels.tsx", v.app), "entry": "Hub"},
            "other": {"view": outside},
        }),
    );
    let moved = v.installed(&config);
    let apps = moved.get("apps").unwrap();
    assert_eq!(apps["hub"]["view"].as_str().unwrap(), Path::new(&view(&moved)).parent().unwrap().join("channels.tsx").to_str().unwrap());
    assert_eq!(apps["hub"]["entry"].as_str(), Some("Hub"));
    assert_eq!(apps["other"]["view"].as_str(), Some(outside.as_str()));
    assert_eq!(view(&config), format!("{}/runtime/views/multiplet/session.tsx", v.app)); // not mutated
}

#[test]
fn test_without_a_host_root_or_with_a_damaged_copy_the_release_path_is_used() {
    let v = Views::new();
    release(&v.root, "one", SESSION);
    v.switch("one");
    assert_eq!(installed(&v.config(), None), v.config());
    let moved = v.installed(&v.config());
    fs::write(view(&moved), "tampered").unwrap();
    assert_eq!(v.installed(&v.config()), v.config());
}

#[test]
fn test_a_second_install_of_the_same_views_reuses_the_copy() {
    let v = Views::new();
    release(&v.root, "one", SESSION);
    v.switch("one");
    let first = v.installed(&v.config());
    let second = v.installed(&v.config());
    assert_eq!(first, second);
    assert_eq!(fs::read_dir(format!("{}/app-views", v.host)).unwrap().count(), 1); // no temporary left
}
