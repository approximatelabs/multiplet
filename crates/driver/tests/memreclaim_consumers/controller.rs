//! Controller ledger transactions tested against the node's actual SQLite schema.
use ::controller::{
    observe::{memory_cursor, LedgerEntry}, Controller, Value,
};
use std::path::Path;

fn controller(root: &Path) -> Controller<()> {
    Controller::new(nodecore::storage::Store::new(root, nodecore::intents::SCHEMA).unwrap(), ())
}
pub fn replay(root: &Path) -> Value {
    let c = controller(root);
    let rows = driver::memreclaim::ledger_tail(root, 200).unwrap();
    let ledger = LedgerEntry::decode_batch(&serde_json::Value::Array(rows.into_iter().map(serde_json::Value::Object).collect())).unwrap();
    c.record_memory_events("f", "u1", &ledger[..2]).unwrap();
    c.record_memory_events("f", "u1", &ledger).unwrap();
    let (cursor, events) = c.connect(|db| {
        let mut stmt = db.connection().prepare("SELECT kind,body FROM events ORDER BY seq").unwrap();
        let events: Vec<Value> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|row| {
                let (kind, body) = row.unwrap();
                let body: Value = serde_json::from_str(&body).unwrap();
                Value::Array(vec![kind.into(), body["seq"].clone()])
            })
            .collect();
        Ok((memory_cursor(db, "u1")?, events))
    }).unwrap();
    Value::Array(vec![
        cursor.into(),
        Value::Array(events),
    ])
}
