//! The node API (node/api/SPEC.md) as data: its version, its path prefix and its routes. The
//! node dispatches by this table and a control plane checks the paths it calls against it, so
//! the two cannot drift.
use regex::Regex;
use std::sync::LazyLock;

/// The contract's version: the node API's (`/node/v1`, `fleet/v1`), reported as `api_version`
/// by `GET /info`. Additive changes (a new route, a new optional field, a new error code) keep
/// it. Removing or renaming a route, field or code, or changing what one means, is a new
/// version: a new prefix, and the node and control plane move to it together (one version, no
/// compatibility modes).
pub const API_VERSION: &str = "1";
/// Every route's path starts with this.
pub const PREFIX: &str = "/node/v1";

/// One route: its method, its path under [`PREFIX`] (`{seg}` is one path segment), and the
/// name the node's handler, metrics and authority table know it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub method: &'static str,
    pub path: &'static str,
    pub name: &'static str,
}
const fn r(method: &'static str, path: &'static str, name: &'static str) -> Route {
    Route { method, path, name }
}

/// The node API's routes, in match order.
pub const ROUTES: &[Route] = &[
    r("GET", r"/info", "info"),
    r("GET", r"/capacity", "capacity"),
    r("GET", r"/admission", "admission"),
    r("POST", r"/admission", "post_admission"),
    r("GET", r"/health", "health"),
    r("GET", r"/metrics", "node_metrics"),
    r("GET", r"/losses", "losses"),
    r("GET", r"/fleets", "list_fleets"),
    r("POST", r"/fleets", "create_fleet"),
    r("POST", r"/validate", "validate"),
    r("GET", r"/fleets/{seg}", "get_fleet"),
    r("POST", r"/fleets/{seg}/operations", "post_operation"),
    r("POST", r"/fleets/{seg}/funding", "funding"),
    r("DELETE", r"/fleets/{seg}", "forget"),
    r("POST", r"/fleets/{seg}/withdraw", "withdraw"),
    r("POST", r"/fleets/{seg}/placement", "placement"),
    r("GET", r"/fleets/{seg}/operations/{seg}", "get_operation"),
    r("GET", r"/fleets/{seg}/events", "events"),
    r("GET", r"/fleets/{seg}/build-log", "build_log"),
    r("GET", r"/fleets/{seg}/metrics", "metrics"),
    r("GET", r"/fleets/{seg}/agents", "agents"),
    r("GET", r"/fleets/{seg}/messages", "messages"),
    r("GET", r"/fleets/{seg}/outbox", "outbox"),
    r("GET", r"/fleets/{seg}/outbox/requests/{seg}", "outbox_request"),
    r("GET", r"/fleets/{seg}/agents/{seg}/transcript", "transcript"),
    r("GET", r"/fleets/{seg}/agents/{seg}/media/{seg}", "agent_media"),
    r("GET", r"/fleets/{seg}/vms", "vms"),
    r("GET", r"/fleets/{seg}/files", "files"),
    r("GET", r"/fleets/{seg}/files/content", "file_content"),
    r("GET", r"/fleets/{seg}/view", "view"),
    r("GET", r"/fleets/{seg}/view/{seg}/api/([a-z]+(?:/[a-z]+)?)", "view_api"),
    r("POST", r"/builds", "post_build"),
    r("POST", r"/builds/resolve", "post_build_resolve"),
    r("GET", r"/builds/{seg}", "get_build"),
    r("PUT", r"/assets/{seg}", "put_asset"),
    r("PUT", r"/fleets/{seg}/secrets/{seg}", "put_secret"),
    r("POST", r"/assets/{seg}/pull", "pull_asset"),
    r("POST", r"/datasets/{seg}/pull", "pull_dataset"),
    r("POST", r"/fleets/{seg}/exports", "post_export"),
    r("GET", r"/fleets/{seg}/exports/{seg}", "get_export"),
    r("POST", r"/fleets/{seg}/exports/{seg}/upload", "export_upload"),
    r("DELETE", r"/fleets/{seg}/exports/{seg}", "delete_export"),
    r("GET", r"/fleets/{seg}/archives", "archives"),
    r("GET", r"/fleets/{seg}/archives/{seg}", "get_archive"),
    r("POST", r"/fleets/{seg}/archives/{seg}/upload", "archive_upload"),
    r("POST", r"/fleets/{seg}/archives/{seg}/stored", "archive_stored"),
    r("GET", r"/fleets/{seg}/storage", "storage"),
];

/// A path segment.
const SEG: &str = r"([^/]+)";

/// The routes as patterns over a full request path: method, pattern, name.
pub fn routes() -> &'static [(&'static str, Regex, &'static str)] {
    static COMPILED: LazyLock<Vec<(&'static str, Regex, &'static str)>> = LazyLock::new(|| {
        // Anchor at end-of-input (\z) with an optional trailing newline so greedy
        // segment captures consume a trailing newline when present.
        ROUTES
            .iter()
            .map(|route| {
                let pattern = format!(r"^{PREFIX}{}(?:\n)?\z", route.path.replace("{seg}", SEG));
                (route.method, Regex::new(&pattern).unwrap(), route.name)
            })
            .collect()
    });
    &COMPILED
}

/// The name of the route `method path` (a full path, query excluded), or None.
pub fn route_of(method: &str, path: &str) -> Option<&'static str> {
    routes().iter().find(|(verb, pattern, _)| *verb == method && pattern.is_match(path)).map(|r| r.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prefix_is_the_version_and_every_route_is_unique() {
        assert_eq!(PREFIX, format!("/node/v{API_VERSION}"));
        let mut seen = std::collections::BTreeSet::new();
        for route in ROUTES {
            assert!(route.path.starts_with('/'), "{route:?}");
            assert!(seen.insert((route.method, route.path)), "{route:?} twice");
        }
        assert_eq!(route_of("GET", "/node/v1/fleets/f1/operations/o1"), Some("get_operation"));
        assert_eq!(route_of("PUT", "/node/v1/fleets/f1/secrets/key"), Some("put_secret"));
        assert_eq!(route_of("GET", "/node/v1/fleets/f1/view/main/api/agents"), Some("view_api"));
        assert_eq!(route_of("PATCH", "/node/v1/fleets"), None);
    }
}
