//! Delivery of the control outbox: a scope whose snapshot cannot be published stays
//! unpublished, its failure recorded once per distinct error, and a strict publish
//! raises the failures together; the tick's retry publishes what is still pending.
#[path = "support/store.rs"]
mod store;
use ::controller::Controller;

fn outbox(store: &nodecore::storage::Store, scope: &str, body: &str) {
    store
        .connect(|db| {
            db.connection()
                .execute("INSERT INTO control_outbox(scope,workspace,sequence,body) VALUES(?1,'',1,?2)", [scope, body])
                .unwrap();
            Ok(())
        })
        .unwrap();
}

fn pending_events(c: &Controller<()>) -> Vec<serde_json::Value> {
    c.connect(|db| {
        Ok(::store::testing::rows(db.connection(), "SELECT body FROM events WHERE kind='control.publication_pending' ORDER BY seq", [], |r| {
            r.get::<_, String>(0)
        })?)
    })
    .unwrap()
    .iter()
    .map(|b| serde_json::from_str(b).unwrap())
    .collect()
}

#[test]
fn an_unpublishable_scope_is_recorded_once_and_raised_together() {
    let dir = tempfile::tempdir().unwrap();
    let store = store::node(dir.path());
    outbox(&store, "build:a", "{}");
    outbox(&store, "build:b", "{}");
    let c = Controller::new(store, ());
    let error = c.publish(&["build:a", "build:b"]).unwrap_err();
    assert_eq!(error.class, "FleetFailures");
    assert!(error.text.contains("authority publication requires reconciliation"), "{}", error.text);
    let events = pending_events(&c);
    assert_eq!(events.iter().map(|e| e["scope"].as_str().unwrap()).collect::<Vec<_>>(), ["build:a", "build:b"]);
    // The same failure again records nothing more; the tick's retry tries them again.
    c.retry_pending_publications().unwrap();
    assert!(c.publish(&["build:a"]).is_err());
    assert_eq!(pending_events(&c).len(), 2);
    let published: i64 = c
        .connect(|db| Ok(::store::testing::first(db.connection(), "SELECT MAX(published_sequence) FROM control_outbox", [])?.unwrap()))
        .unwrap();
    assert_eq!(published, 0, "nothing was published");
}

#[test]
fn a_dirty_scope_is_published_by_publish_dirty_and_a_missing_scope_is_nothing_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let store = store::node(dir.path());
    outbox(&store, "build:a", "{}");
    let c = Controller::new(store, ());
    c.publish_dirty().unwrap();
    c.mark_dirty("build:a");
    c.mark_dirty("build:gone");
    assert!(c.publish_dirty().is_err(), "the dirty scope is tried");
    assert_eq!(pending_events(&c).len(), 1);
    c.publish(&["build:gone"]).unwrap();
}
