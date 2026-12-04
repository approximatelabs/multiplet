//! Capability preflight: what a fleet needs of the node's driver (cold stop for a burst,
//! memory burst, a served model profile, and adapters its model offers).
use nodecore::{backends, fleetfile, doc, Value};

struct CapBackend {
    caps: Vec<&'static str>,
    advertised: Value,
}
fn validate_capabilities(doc: &Value, backend: &CapBackend) -> nodecore::Result<()> {
    let mut receipt = backend.advertised.clone();
    receipt["capabilities"] = serde_json::json!(backend.caps);
    backends::validate_capabilities(doc, &serde_json::from_value(receipt).unwrap())
}

#[test]
fn test_capability_preflight_enforces_burst_profiles_and_adapters() {
    let norm = |s: &str| fleetfile::normalize(&doc::loads(s).unwrap(), true).unwrap();

    // Backend without durable cold_stop is refused.
    let burst = norm(r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"b"},"spec":{"command":"work","agents":[{"name":"a","vm":{"memoryMiB":600,"memoryLimitMiB":1024}}]}}"#);
    let no_cold = CapBackend {
        caps: vec!["connection_logging", "network_isolation", "volumes", "memory_burst"],
        advertised: doc::loads(r#"{"models":[{"name":"default"}]}"#).unwrap(),
    };
    assert_eq!(validate_capabilities(&burst, &no_cold).unwrap_err().class, "Unsupported");

    // Memory burst requires memory_burst capability.
    let no_burst = CapBackend {
        caps: vec!["cold_stop", "connection_logging", "network_isolation", "volumes"],
        advertised: doc::loads(r#"{"models":[{"name":"default"}]}"#).unwrap(),
    };
    assert_eq!(validate_capabilities(&burst, &no_burst).unwrap_err().class, "Unsupported");
    let with_burst = CapBackend {
        caps: vec!["cold_stop", "connection_logging", "network_isolation", "volumes", "memory_burst"],
        advertised: doc::loads(r#"{"models":[{"name":"default"}]}"#).unwrap(),
    };
    validate_capabilities(&burst, &with_burst).unwrap();

    // Unserved model profile is refused.
    let unserved = norm(r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"m"},"spec":{"command":"work","model":"missing-model","agents":[{"name":"a"}]}}"#);
    assert_eq!(validate_capabilities(&unserved, &with_burst).unwrap_err().class, "Unsupported");

    // Adapter requires agent_adapters capability and must be offered by the agent's model profile.
    let adapted = norm(r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"a"},"spec":{"command":"work","model":{"profile":"glm"},"images":{"w":{"base":"golden"}},"vmGroups":[{"name":"v","count":1,"template":{"image":"w","memoryMiB":512}}],"agentGroups":[{"name":"ag","count":1,"binding":{"vmGroup":"v","mode":"oneToOne"},"adapter":"sql"}]}}"#);
    let no_cap = CapBackend {
        caps: vec!["cold_stop", "connection_logging", "network_isolation"],
        advertised: doc::loads(r#"{"models":[{"name":"glm","adapters":["sql"]}]}"#).unwrap(),
    };
    assert_eq!(validate_capabilities(&adapted, &no_cap).unwrap_err().class, "Unsupported");
    let wrong_adapter = CapBackend {
        caps: vec!["cold_stop", "connection_logging", "network_isolation", "agent_adapters"],
        advertised: doc::loads(r#"{"models":[{"name":"glm","adapters":["other"]}]}"#).unwrap(),
    };
    assert_eq!(validate_capabilities(&adapted, &wrong_adapter).unwrap_err().class, "Unsupported");
    let ok_adapter = CapBackend {
        caps: vec!["cold_stop", "connection_logging", "network_isolation", "agent_adapters"],
        advertised: doc::loads(r#"{"models":[{"name":"glm","adapters":["sql"]}]}"#).unwrap(),
    };
    validate_capabilities(&adapted, &ok_adapter).unwrap();
}
