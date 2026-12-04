-- The schema objects a previous-release node database has (dumped from what that
-- release's Store::new creates), without the index retired_unfinished that a database
-- only ever opened by the node service lacks, then synthetic rows. No production data.
CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE fleets(
 seq INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE NOT NULL, uid TEXT NOT NULL,
 generation INTEGER NOT NULL, observed_generation INTEGER NOT NULL DEFAULT 0,
 spec TEXT NOT NULL, active_seconds REAL NOT NULL DEFAULT 0,
 accounted_at REAL, prepared INTEGER NOT NULL DEFAULT 0, error TEXT,
 created REAL NOT NULL, updated REAL NOT NULL, workspace TEXT, status_note TEXT,
 observed TEXT NOT NULL DEFAULT 'stopped', job TEXT);
CREATE TABLE revisions(fleet TEXT, generation INTEGER, spec TEXT, at REAL,
 PRIMARY KEY(fleet,generation));
CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT, fleet TEXT,
 kind TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL);
CREATE TABLE operations(id TEXT PRIMARY KEY, request_key TEXT UNIQUE,
 fingerprint TEXT NOT NULL, fleet TEXT, kind TEXT NOT NULL, payload TEXT NOT NULL,
 status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, result TEXT, error TEXT, context TEXT,
 created REAL NOT NULL, updated REAL NOT NULL);
CREATE TABLE archives(id TEXT PRIMARY KEY, fleet TEXT, path TEXT,
 sha256 TEXT, summary TEXT, created REAL);
CREATE TABLE identities(fleet TEXT, kind TEXT, name TEXT, retired INTEGER DEFAULT 0,
 PRIMARY KEY(fleet,kind,name));
CREATE TABLE project_changes(seq INTEGER PRIMARY KEY AUTOINCREMENT,
 fleet TEXT NOT NULL, stream TEXT NOT NULL, record TEXT NOT NULL);
CREATE INDEX project_changes_by_fleet ON project_changes(fleet,seq);
CREATE TABLE builds(
 tag TEXT PRIMARY KEY, image TEXT NOT NULL, base TEXT NOT NULL, setup TEXT,
 seed TEXT, config TEXT NOT NULL, phase TEXT NOT NULL, error TEXT,
 workspace TEXT NOT NULL, submitted_by TEXT, operation_id TEXT,
 attempts INTEGER NOT NULL DEFAULT 0, size_mib INTEGER,
 created REAL NOT NULL, updated REAL NOT NULL);
CREATE TABLE node_requests(
 request_id TEXT PRIMARY KEY, fleet TEXT, kind TEXT NOT NULL, body_sha256 TEXT NOT NULL,
 status TEXT NOT NULL, response TEXT, target TEXT, error TEXT,
 created REAL NOT NULL, updated REAL NOT NULL);
CREATE INDEX node_requests_by_fleet ON node_requests(fleet,created);
CREATE TABLE control_outbox(scope TEXT PRIMARY KEY, workspace TEXT NOT NULL,
 sequence INTEGER NOT NULL, body TEXT NOT NULL, applied_sequence INTEGER NOT NULL DEFAULT 0, published_sequence INTEGER NOT NULL DEFAULT 0);
CREATE TABLE retired_records(fleet TEXT PRIMARY KEY, through INTEGER NOT NULL,
 source TEXT NOT NULL, at REAL NOT NULL, done REAL, changes INTEGER NOT NULL DEFAULT 0,
 requests INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0);
CREATE TABLE provider_answers(profile TEXT PRIMARY KEY, at REAL NOT NULL,
 status INTEGER, since REAL, unused REAL);
CREATE TABLE provider_affected(profile TEXT, fleet TEXT, agent TEXT, last_seen REAL NOT NULL,
 PRIMARY KEY(profile,fleet,agent));
CREATE TRIGGER provider_cleared AFTER UPDATE OF status ON provider_answers
 WHEN OLD.status IS NOT NULL AND NEW.status IS NULL BEGIN
 DELETE FROM provider_affected WHERE profile=NEW.profile; END;
CREATE TABLE intents(seq INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT UNIQUE,
  scope TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL, follows TEXT);
CREATE INDEX intents_by_scope ON intents(scope, seq);
CREATE TRIGGER intents_insert_only_update BEFORE UPDATE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
CREATE TRIGGER intents_insert_only_delete BEFORE DELETE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
CREATE TABLE intent_heads(scope TEXT PRIMARY KEY, seq INTEGER NOT NULL, state TEXT NOT NULL);
CREATE INDEX fleets_by_uid ON fleets(uid);
CREATE INDEX fleets_console ON fleets(seq,name,uid,generation,active_seconds,created,workspace,error);
CREATE INDEX node_request_owners ON node_requests(fleet)
 WHERE kind='create' AND status!='withdrawn' AND fleet IS NOT NULL;
CREATE INDEX start_errors ON operations(fleet, updated DESC) WHERE kind='start' AND error IS NOT NULL;
CREATE INDEX operations_by_fleet ON operations(fleet,kind,status);
CREATE INDEX operations_by_kind ON operations(kind,status);
CREATE INDEX events_by_fleet ON events(fleet,seq);
CREATE INDEX events_by_kind ON events(kind,seq);
CREATE INDEX archives_by_fleet ON archives(fleet);
CREATE INDEX affected_by_fleet ON provider_affected(fleet);
CREATE INDEX builds_by_submitter ON builds(submitted_by) WHERE submitted_by IS NOT NULL;
CREATE INDEX control_by_owner ON control_outbox(json_extract(body,'$.owner'))
 WHERE json_extract(body,'$.owner') IS NOT NULL;
CREATE INDEX console_control ON control_outbox(scope,json_object('requested', json_extract(body,'$.requested'),'constraints', json_extract(body,'$.constraints'),'budget', json_object('ceiling_seconds', json_extract(body,'$.budget.ceiling_seconds'))));
CREATE INDEX outbox_unapplied ON control_outbox(scope) WHERE published_sequence<sequence OR applied_sequence<sequence;
CREATE INDEX outbox_unpublished_stops ON control_outbox(scope) WHERE json_extract(body,'$.requested')='stopped' AND json_type(body,'$.stopped_at') IS NULL;
CREATE TABLE fleet_console_specs(seq INTEGER PRIMARY KEY, summary TEXT NOT NULL);
CREATE VIEW fleet_console_documents AS
 SELECT seq, json_object('state',json_extract(spec,'$.spec.state'),
    'lifetime',json_extract(spec,'$.spec.lifetime'),
    'agents',json_array_length(spec,'$.spec.agents'), 'vms',json_array_length(spec,'$.spec.vms'),
    'models',(SELECT json_group_array(model) FROM (
        SELECT model FROM (
            SELECT -1 AS position, json_extract(spec,'$.spec.model.profile') AS model
            UNION ALL
            SELECT a.key, json_extract(a.value,'$.model')
              FROM json_each(f.spec,'$.spec.agents') a WHERE json_extract(a.value,'$.model') > ''
        ) GROUP BY model ORDER BY min(position)
    ))) AS summary FROM fleets f;
CREATE TRIGGER console_spec_insert AFTER INSERT ON fleets BEGIN
    INSERT INTO fleet_console_specs SELECT * FROM fleet_console_documents WHERE seq=NEW.seq
      ON CONFLICT(seq) DO UPDATE SET summary=excluded.summary;
END;
CREATE TRIGGER console_spec_update AFTER UPDATE OF spec ON fleets BEGIN
    INSERT INTO fleet_console_specs SELECT * FROM fleet_console_documents WHERE seq=NEW.seq
      ON CONFLICT(seq) DO UPDATE SET summary=excluded.summary;
END;
CREATE TRIGGER console_spec_delete AFTER DELETE ON fleets BEGIN
    DELETE FROM fleet_console_specs WHERE seq=OLD.seq;
END;
CREATE INDEX heads_unsettled ON intent_heads(scope) WHERE json_extract(state,'$.requested') IS NOT 'stopped' OR json_extract(state,'$.effective') IS NOT 'stopped' OR json_type(state,'$.constraints."cleanup-pending"') IS NOT NULL;
CREATE INDEX heads_by_stop ON intent_heads(json_extract(state,'$.stopped_at'));
CREATE INDEX fleets_unsettled ON fleets(seq) WHERE observed IS NOT 'stopped' OR job IS NOT NULL;
CREATE INDEX operations_unfinished ON operations(status,fleet) WHERE status IN ('pending','queued','running','retry');
CREATE INDEX stops_by_time ON operations(kind,updated,fleet);
CREATE TRIGGER project_revisions_insert AFTER INSERT ON revisions WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'revisions',json_object('fleet',NEW.fleet,'generation',NEW.generation,'spec',NEW.spec,'at',NEW.at)); END;
CREATE TRIGGER project_events_insert AFTER INSERT ON events WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'events',json_object('seq',NEW.seq,'fleet',NEW.fleet,'kind',NEW.kind,'body',NEW.body,'at',NEW.at)); END;
CREATE TRIGGER project_operations_insert AFTER INSERT ON operations WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'operations',json_object('id',NEW.id,'request_key',NEW.request_key,'fingerprint',NEW.fingerprint,'fleet',NEW.fleet,'kind',NEW.kind,'payload',NEW.payload,'status',NEW.status,'attempts',NEW.attempts,'result',NEW.result,'error',NEW.error,'context',NEW.context,'created',NEW.created,'updated',NEW.updated)); END;
CREATE TRIGGER project_operations_update AFTER UPDATE ON operations WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'operations',json_object('id',NEW.id,'request_key',NEW.request_key,'fingerprint',NEW.fingerprint,'fleet',NEW.fleet,'kind',NEW.kind,'payload',NEW.payload,'status',NEW.status,'attempts',NEW.attempts,'result',NEW.result,'error',NEW.error,'context',NEW.context,'created',NEW.created,'updated',NEW.updated)); END;
CREATE TRIGGER project_identities_insert AFTER INSERT ON identities WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'identities',json_object('fleet',NEW.fleet,'kind',NEW.kind,'name',NEW.name,'retired',NEW.retired)); END;
CREATE TRIGGER project_identities_update AFTER UPDATE ON identities WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'identities',json_object('fleet',NEW.fleet,'kind',NEW.kind,'name',NEW.name,'retired',NEW.retired)); END;
CREATE TRIGGER project_archives_insert AFTER INSERT ON archives WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'archives',json_object('id',NEW.id,'fleet',NEW.fleet,'path',NEW.path,'sha256',NEW.sha256,'summary',NEW.summary,'created',NEW.created)); END;
PRAGMA user_version=14;
-- Synthetic rows, each fleet's document in its row as that release stored it.
INSERT INTO fleets(name,uid,generation,spec,created,updated,workspace) VALUES
 ('alpha','uid-alpha',2,'{"spec":{"state":"running","lifetime":"1h","agents":[{"name":"a1","model":"m-small"}],"vms":[]}}',1.0,2.0,'ws'),
 ('beta','uid-beta',1,'{"spec":{"state":"stopped","agents":[{"name":"b1"},{"name":"b2","model":"m-large"}],"vms":[{"name":"v"}]}}',3.0,3.0,'ws');
INSERT INTO revisions VALUES
 ('alpha',1,'{"spec":{"state":"running","agents":[]}}',1.0),
 ('alpha',2,'{"spec":{"state":"running","lifetime":"1h","agents":[{"name":"a1","model":"m-small"}],"vms":[]}}',2.0),
 ('beta',1,'{"spec":{"state":"stopped","agents":[{"name":"b1"},{"name":"b2","model":"m-large"}],"vms":[{"name":"v"}]}}',3.0);
INSERT INTO events(fleet,kind,body,at) VALUES ('alpha','fleet.created','{"by":"tester"}',1.0);
INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated) VALUES
 ('op-1','fp-1','alpha','stop','{"reason":"requested"}','queued',2.0,2.0);
UPDATE operations SET status='done', attempts=1, result='{}', updated=4.0 WHERE id='op-1';
-- Both fleets stopped, their lifecycle records folded (intent heads), so a node started
-- on this database has nothing to do for them.
INSERT INTO intents(scope,body,at) VALUES
 ('fleet:uid-alpha','{"requested":"stopped"}',2.5),
 ('fleet:uid-beta','{"requested":"stopped"}',3.5);
INSERT INTO intent_heads(scope,seq,state) VALUES
 ('fleet:uid-alpha',1,'{"requested":"stopped","effective":"stopped","epoch":1,"constraints":{},"stopped_at":2.5}'),
 ('fleet:uid-beta',2,'{"requested":"stopped","effective":"stopped","epoch":1,"constraints":{},"stopped_at":3.5}');
