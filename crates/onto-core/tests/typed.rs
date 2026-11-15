//! The typed ontology, stage 1 (docs/design/TYPED.md): what the new
//! declarations leave alone (built-in packages, documents stored before
//! them), the `date` type where the code coerces and compares by type,
//! replays that move values stored before a rule (D6), and the writer fence
//! (D8) on the in-memory store and on PostgreSQL (`pg`, when a test
//! database is set; see `common`).

mod common;

use std::sync::Arc;

use serde_json::{Map, Value, json};

use onto_core::action_types::ApplyOptions;
use onto_core::explorer::{ExploreSpec, Filter, FilterOp};
use onto_core::live_schema::{SchemaMode, diff, fingerprint};
use onto_core::proposals::ProposalInput;
use onto_core::schema::{PACKAGES, PropertyDef, TYPED_WRITER};
use onto_core::store::{MemoryStore, Snapshot, Store, StoreStats, VersionRecord, WRITER_VERSION, WriteBatch};
use onto_core::{
    ActionContext, Entity, EntityInput, Error, Event, EventFilter, Mutation, Ontology, OntologyOptions, Principal,
    Schema, SchemaChangeSet,
};

fn admin() -> Principal {
    Principal::admin("ada")
}

fn ctx() -> ActionContext {
    ActionContext::new(admin(), "default")
}

fn set(v: Value) -> SchemaChangeSet {
    serde_json::from_value(v).expect("change set")
}

/// A change set that adds `account`, with an enforced unique tuple.
fn unique_email() -> SchemaChangeSet {
    set(json!({ "message": "one account per email", "changes": [
        { "op": "put_object_type", "name": "account", "def": {
            "properties": { "email": { "type": "string" } }, "unique": [["email"]] } } ] }))
}

/// A change set that adds a plain property, using no typed declaration.
fn plain_change() -> SchemaChangeSet {
    set(json!({ "changes": [
        { "op": "put_property", "object_type": "service", "name": "runbook_url", "def": { "type": "string" } } ] }))
}

/// Every built-in package, layered on what it needs: alone when it loads
/// alone, else on enterprise, else on enterprise and data-catalog.
fn builtin_schemas() -> Vec<(&'static str, Schema)> {
    PACKAGES
        .iter()
        .map(|(name, text)| {
            let schema = Schema::from_toml(text)
                .or_else(|_| {
                    let mut s = Schema::enterprise();
                    s.extend_toml(text).map(|()| s)
                })
                .or_else(|_| {
                    let mut s = Schema::enterprise();
                    s.extend_toml(onto_core::schema::DATA_CATALOG_SCHEMA)?;
                    s.extend_toml(text).map(|()| s)
                })
                .unwrap_or_else(|e| panic!("package {name} does not load: {e}"));
            (*name, schema)
        })
        .collect()
}

/// Paths of the typed ontology's keys anywhere in a schema document.
fn typed_keys(doc: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let defs = |section: &str| doc[section].as_object().into_iter().flatten();
    let props = |owner: &str, def: &Value, out: &mut Vec<String>| {
        for (p, d) in def["properties"].as_object().into_iter().flatten() {
            for key in ["min", "max", "items"] {
                if d.get(key).is_some() {
                    out.push(format!("{owner}.{p}.{key}"));
                }
            }
            if d["type"] == "date" {
                out.push(format!("{owner}.{p}: date"));
            }
        }
    };
    for (name, t) in defs("object_types") {
        for key in ["unique", "closed", "instruction"] {
            if t.get(key).is_some() {
                out.push(format!("object_types.{name}.{key}"));
            }
        }
        props(&format!("object_types.{name}"), t, &mut out);
    }
    for (name, i) in defs("interfaces") {
        props(&format!("interfaces.{name}"), i, &mut out);
    }
    for (name, l) in defs("link_types") {
        for key in ["properties", "closed", "card", "inverse_card", "instruction"] {
            if l.get(key).is_some() {
                out.push(format!("link_types.{name}.{key}"));
            }
        }
    }
    out
}

#[test]
fn builtin_packages_serialize_without_any_typed_key() {
    for (name, schema) in builtin_schemas() {
        let doc = serde_json::to_value(&schema).unwrap();
        assert_eq!(typed_keys(&doc), Vec::<String>::new(), "package {name}");
        assert!(!schema.uses_typed_features(), "package {name}");
        // So its stored documents and fingerprint stay byte for byte.
        let back = Schema::from_json(doc.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), doc, "package {name}");
        assert_eq!(fingerprint(&back), fingerprint(&schema), "package {name}");
    }
}

/// A schema document as main stored it, before the typed ontology: an
/// object type with a backing, constraints and an enum without values (a
/// lint finding, D7), an interface, a link type with a join table.
const STORED_ON_MAIN: &str = r##"{
  "name": "shop", "version": 3,
  "object_types": {
    "customer": { "name": "customer", "label": "Customer", "category": "actor",
      "properties": { "email": { "type": "string", "required": true, "pattern": "^[^@]+@[^@]+$" },
                      "level": { "type": "enum" } },
      "constraints": { "unique": ["email"] } },
    "order": { "name": "order", "category": "thing", "implements": ["priced"], "states": ["placed", "paid"],
      "properties": { "placed_at": { "type": "timestamp" }, "tags": { "type": "list" } },
      "backing": { "source": "wh", "table": "sales.orders", "key": ["id"], "sync": true,
                   "links": { "placed_by": "customer_id" } } },
    "tag": { "name": "tag", "category": "thing" }
  },
  "link_types": {
    "placed_by": { "name": "placed_by", "from": ["order"], "to": ["customer"], "inverse": "orders",
                   "cardinality": "one", "weight": 0.5 },
    "tagged": { "name": "tagged", "from": ["order"], "to": ["tag"], "cardinality": "many", "weight": 1.0,
                "backing": { "source": "wh", "table": "sales.order_tags", "from": "order_id", "to": "tag_id" } }
  },
  "rules": [],
  "analysis": { "root_cause": [], "impact": [], "scope": [], "containment": [], "estimate_property": "estimate" },
  "interfaces": { "priced": { "name": "priced", "properties": { "amount": { "type": "float" } } } },
  "glossary": { "kinds": {}, "relations": {}, "dimensions": {} },
  "metrics": {},
  "action_types": {}
}"##;

#[test]
fn a_document_stored_before_typed_declarations_round_trips_unchanged() {
    let doc: Value = serde_json::from_str(STORED_ON_MAIN).unwrap();
    let schema = Schema::from_json(doc.clone()).expect("a stored version still opens");
    assert!(!schema.uses_typed_features());
    assert_eq!(serde_json::to_value(&schema).unwrap(), doc);
    let reparsed: Schema = serde_json::from_value(doc.clone()).unwrap();
    assert_eq!(fingerprint(&reparsed), fingerprint(&schema));
}

#[test]
fn link_property_changes_are_listed_by_name() {
    let base = Schema::from_toml("[object_types.a]\n[link_types.r]\nfrom = ['a']\nto = ['a']\n").unwrap();
    let mut next = base.clone();
    next.extend_toml("[link_types.r]\nfrom = ['a']\nto = ['a']\nproperties.since = { type = 'date' }\ncard = '0..1'\n")
        .unwrap();
    let d = diff(&base, &next);
    let fields: Vec<&str> = d
        .entries
        .iter()
        .filter(|e| e.section == "link_types")
        .flat_map(|e| e.fields.iter().map(String::as_str))
        .collect();
    assert_eq!(fields, vec!["card", "properties.since"]);
}

#[test]
fn connector_coercion_turns_dates_into_calendar_days() {
    let def: PropertyDef = serde_json::from_value(json!({ "type": "date" })).unwrap();
    let coerce = |v: Value| onto_core::objects::coerce(&def, &v);
    assert_eq!(coerce(json!("2026-10-17")), Some(json!("2026-10-17")));
    assert_eq!(coerce(json!("2026-10-17 23:30:00-02:00")), Some(json!("2026-10-18")), "the UTC day");
    assert_eq!(coerce(json!(1_792_238_400_000_i64)), Some(json!("2026-10-17")), "epoch milliseconds");
    assert_eq!(coerce(json!("next friday")), None);
    assert_eq!(coerce(json!(true)), None);
    assert_eq!(coerce(Value::Null), Some(Value::Null));
    // An instant outside the years 0000 to 9999 has no YYYY-MM-DD: cleared,
    // not turned into a string the property refuses (which would drop the row).
    for far in [json!(1_000_000_000_000_000_i64), json!(i64::MAX), json!(i64::MIN), json!("0000-01-01T00:30:00+01:00")]
    {
        assert_eq!(coerce(far.clone()), None, "{far}");
    }
}

#[test]
fn converting_a_property_to_date_coerces_its_values() {
    let o = Ontology::in_memory(Schema::enterprise());
    for (key, due) in [("a", json!("2026-10-17T09:00:00Z")), ("b", json!(1_792_238_400_000_i64)), ("c", json!("soon"))]
    {
        o.upsert(&ctx(), EntityInput::new("service", key, key).prop("launch", due)).unwrap();
    }
    let s = set(json!({ "changes": [ { "op": "put_property", "object_type": "service", "name": "launch",
        "def": { "type": "date" }, "migrations": [ { "action": "convert" } ] } ] }));
    let plan = o.schema_plan(&admin(), &s).unwrap();
    assert!(plan.applicable(), "{plan:?}");
    o.schema_apply(&ctx(), s).unwrap();
    let launch = |id: &str| o.get(&admin(), id).unwrap().props.get("launch").cloned();
    assert_eq!(launch("service:a"), Some(json!("2026-10-17")));
    assert_eq!(launch("service:b"), Some(json!("2026-10-17")));
    assert_eq!(launch("service:c"), None, "a value that is no date is cleared");
}

#[test]
fn explorer_filters_order_dates_as_text() {
    let mut schema = Schema::enterprise();
    schema.extend_toml("[object_types.service]\nproperties.launch = { type = 'date' }\n").unwrap();
    let o = Ontology::in_memory(schema);
    for (key, day) in [("a", "2026-01-31"), ("b", "2026-02-01"), ("c", "2026-10-17")] {
        o.upsert(&ctx(), EntityInput::new("service", key, key).prop("launch", day)).unwrap();
    }
    let total = |filter: Filter| {
        let spec = ExploreSpec { kind: "service".into(), filters: vec![filter], ..Default::default() };
        o.explore(&admin(), &spec).unwrap().total
    };
    assert_eq!(total(Filter::new("launch", FilterOp::Gte, json!("2026-02-01"))), 2);
    assert_eq!(total(Filter::new("launch", FilterOp::Lt, json!("2026-02-01"))), 1);
    assert_eq!(total(Filter::new("launch", FilterOp::Eq, json!("2026-10-17"))), 1);
    // Not searchable text, like a timestamp.
    let c = o.get(&admin(), "service:c").unwrap();
    assert!(!onto_core::engine::searchable_text(&o.schema(), &c).contains("2026"));
}

#[test]
fn writes_refuse_values_outside_the_new_property_rules() {
    let mut schema = Schema::enterprise();
    schema
        .extend_toml(
            "[object_types.service]\nproperties.launch = { type = 'date' }\n\
             properties.replicas = { type = 'int', min = 1, max = 9 }\n\
             properties.zones = { type = 'list', items = 'string', max_length = 4 }\n",
        )
        .unwrap();
    let o = Ontology::in_memory(schema);
    let write = |prop: &str, v: Value| o.upsert(&ctx(), EntityInput::new("service", "s", "S").prop(prop, v));
    write("launch", json!("2026-10-17")).unwrap();
    write("replicas", json!(9)).unwrap();
    write("zones", json!(["eu-1"])).unwrap();
    for (prop, bad, expected) in [
        ("launch", json!("2026-02-30"), "date (YYYY-MM-DD)"),
        ("launch", json!(1_792_238_400_000_i64), "date (YYYY-MM-DD)"),
        ("replicas", json!(10), "int between 1 and 9"),
        ("zones", json!(["eu-west-1"]), "list of string of at most 4 characters"),
        ("zones", json!(["eu", null]), "list of string"),
    ] {
        let e = write(prop, bad.clone()).unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m.contains(expected)), "{prop} = {bad}: {e}");
        assert_eq!(e.check(), Some("bad_value"), "{prop} = {bad}: {e}");
    }
    // A value of the wrong JSON type fails a rule older than the typed
    // ontology: its refusal has no check tag.
    for (prop, bad) in [("replicas", json!("many")), ("zones", json!("eu"))] {
        let e = write(prop, bad.clone()).unwrap_err();
        assert!(matches!(&e, Error::Invalid(_)) && e.check().is_none(), "{prop} = {bad}: {e}");
    }
    let e = write("replicas", json!("many")).unwrap_err();
    assert_eq!(e.to_string(), r#"invalid: service.replicas must be int between 1 and 9, got "many""#);
}

/// Enterprise with `service.replicas` (an int with no range yet) and an
/// action that sets it.
fn replica_schema() -> Schema {
    let mut s = Schema::enterprise();
    s.extend_toml(
        r#"
[object_types.service]
properties.replicas = { type = "int" }

[action_types.scale]
description = "Run three replicas of a service."
risk = "low"
parameters.service = { type = "entity", kinds = ["service"], required = true }

[[action_types.scale.effects]]
patch = { id = "{service}", props = { replicas = 3 } }
"#,
    )
    .unwrap();
    s
}

/// A memory store that opens holding `.1`: data stored before the schema
/// in force, which no write of this build judged (a config-mode file change
/// that adds a range leaves such data, for one).
struct Seeded(MemoryStore, Vec<Entity>);

impl Store for Seeded {
    fn load(&self) -> onto_core::Result<Snapshot> {
        Ok(Snapshot { entities: self.1.clone(), ..Default::default() })
    }
    fn write(&self, batch: &WriteBatch) -> onto_core::Result<u64> {
        self.0.write(batch)
    }
    fn events(&self, filter: &EventFilter) -> onto_core::Result<Vec<Event>> {
        self.0.events(filter)
    }
    fn kv_put(&self, ns: &str, key: &str, value: &Value, expires_at: Option<i64>) -> onto_core::Result<()> {
        self.0.kv_put(ns, key, value, expires_at)
    }
    fn kv_get(&self, ns: &str, key: &str) -> onto_core::Result<Option<Value>> {
        self.0.kv_get(ns, key)
    }
    fn kv_delete(&self, ns: &str, key: &str) -> onto_core::Result<()> {
        self.0.kv_delete(ns, key)
    }
    fn kv_scan(&self, ns: &str, prefix: &str) -> onto_core::Result<Vec<(String, Value)>> {
        self.0.kv_scan(ns, prefix)
    }
    fn stats(&self) -> onto_core::Result<StoreStats> {
        self.0.stats()
    }
    fn versions(&self, id: &str, limit: usize) -> onto_core::Result<Vec<VersionRecord>> {
        self.0.versions(id, limit)
    }
    fn versions_since(&self, since: i64, limit: usize) -> onto_core::Result<Vec<VersionRecord>> {
        self.0.versions_since(since, limit)
    }
}

/// A stored service, with `replicas` when given.
fn stored_service(key: &str, replicas: Option<i64>) -> Entity {
    Entity {
        id: format!("service:{key}"),
        kind: "service".into(),
        workspace: "default".into(),
        title: key.into(),
        state: None,
        props: replicas.map(|n| Map::from_iter([("replicas".to_string(), json!(n))])).unwrap_or_default(),
        aliases: Vec::new(),
        provenance: None,
        created_at: 1,
        updated_at: 1,
        revision: 1,
    }
}

#[test]
fn replays_move_values_stored_before_a_range_was_declared() {
    let legacy = vec![stored_service("a", Some(-5)), stored_service("dup", Some(-5)), stored_service("keep", None)];
    let mut ranged = replica_schema();
    ranged.extend_toml("[object_types.service]\nproperties.replicas = { type = 'int', min = 1 }\n").unwrap();
    let store = Arc::new(Seeded(MemoryStore::default(), legacy));
    let o = Ontology::open(ranged, store, OntologyOptions::default()).unwrap();
    let replicas = |id: &str| o.get(&admin(), id).unwrap().props.get("replicas").cloned();
    assert_eq!(replicas("service:a"), Some(json!(-5)));
    // A new write is judged by the range.
    let e = o.upsert(&ctx(), EntityInput::new("service", "c", "C").prop("replicas", -7)).unwrap_err();
    assert_eq!(e.check(), Some("bad_value"), "{e}");
    // Replays are not (D6): an entity merge moves the duplicate's value...
    o.merge(&ctx(), "service:keep", "service:dup").unwrap();
    assert_eq!(replicas("service:keep"), Some(json!(-5)));
    // ...an action undo restores the value the action replaced...
    let params = json!({ "service": "service:a" }).as_object().cloned().unwrap();
    let r = o.apply_action(&ctx(), "scale", &params, ApplyOptions::default()).unwrap();
    assert_eq!((r.status.as_str(), replicas("service:a")), ("applied", Some(json!(3))), "{:?}", r.reason);
    o.undo_action(&ctx(), &r.id, false).unwrap();
    assert_eq!(replicas("service:a"), Some(json!(-5)));
    // ...and a schema migration re-creates objects with their stored values.
    let rename = set(json!({ "changes": [
        { "op": "rename_property", "object_type": "service", "from": "replicas", "to": "instances" } ] }));
    let plan = o.schema_plan(&admin(), &rename).unwrap();
    assert!(plan.applicable(), "{plan:?}");
    // The plan says what moves unjudged.
    assert!(
        plan.warnings.iter().any(|w| w.starts_with(
            "2 service entities move values into service.instances that are not int of at least 1; they were stored before that rule"
        )),
        "{:?}",
        plan.warnings
    );
    o.schema_apply(&ctx(), rename).unwrap();
    assert_eq!(o.get(&admin(), "service:a").unwrap().props.get("instances"), Some(&json!(-5)));
    assert_eq!(o.get(&admin(), "service:keep").unwrap().props.get("instances"), Some(&json!(-5)));
}

/// `fleet` and the interface `sized` declare `replicas`; `pool` extends
/// `fleet`, implements `sized`, and its object `pool:a` holds `-5`.
fn fleet_world() -> Ontology {
    let mut s = Schema::enterprise();
    s.extend_toml(
        "[interfaces.sized]\nproperties.replicas = { type = 'int' }\n\
         [object_types.fleet]\nproperties.replicas = { type = 'int' }\n\
         [object_types.pool]\nextends = 'fleet'\nimplements = ['sized']\n",
    )
    .unwrap();
    let o = Ontology::in_memory(s);
    o.upsert(&ctx(), EntityInput::new("pool", "a", "A").prop("replicas", -5)).unwrap();
    o
}

fn prop_of(o: &Ontology, id: &str, prop: &str) -> Option<Value> {
    o.get(&admin(), id).unwrap().props.get(prop).cloned()
}

#[test]
fn set_default_is_judged_against_every_kind_it_lands_in() {
    // A supertype or an interface selector reaches a subtype whose
    // definition is stricter than the selector's.
    for selector in ["fleet", "sized"] {
        let o = fleet_world();
        let ranged = |value: i64| {
            set(json!({ "changes": [ { "op": "put_property", "object_type": "pool", "name": "replicas",
                "def": { "type": "int", "min": 1 } } ],
                "migrations": [ { "action": "set_default", "kind": selector, "property": "replicas", "value": value } ] }))
        };
        let plan = o.schema_plan(&admin(), &ranged(-9)).unwrap();
        assert!(!plan.valid, "{selector}: {plan:?}");
        assert_eq!(plan.errors, vec!["set_default: -9 does not fit pool.replicas (int of at least 1)"], "{selector}");
        assert!(o.schema_apply(&ctx(), ranged(-9)).is_err(), "{selector}");
        assert_eq!(prop_of(&o, "pool:a", "replicas"), Some(json!(-5)), "{selector}");
        o.schema_apply(&ctx(), ranged(2)).unwrap();
        assert_eq!(prop_of(&o, "pool:a", "replicas"), Some(json!(2)), "{selector}");
    }
    // The same holds for a default that fills a newly required property.
    let o = fleet_world();
    let required = set(json!({ "changes": [ { "op": "put_property", "object_type": "pool", "name": "size",
        "def": { "type": "int", "min": 1, "required": true } } ],
        "migrations": [ { "action": "set_default", "kind": "fleet", "property": "size", "value": 0 } ] }));
    let plan = o.schema_plan(&admin(), &required).unwrap();
    assert_eq!(plan.errors, vec!["set_default: 0 does not fit pool.size (int of at least 1)"], "{plan:?}");
}

#[test]
fn retyping_into_a_stricter_kind_needs_a_migration_for_the_values_it_breaks() {
    let world = || {
        let mut s = Schema::enterprise();
        s.extend_toml(
            "[object_types.old_pool]\nproperties.replicas = { type = 'int' }\n\
             [object_types.new_pool]\nproperties.replicas = { type = 'int', min = 1 }\n",
        )
        .unwrap();
        let o = Ontology::in_memory(s);
        o.upsert(&ctx(), EntityInput::new("old_pool", "a", "A").prop("replicas", -5)).unwrap();
        o.upsert(&ctx(), EntityInput::new("old_pool", "b", "B").prop("replicas", 4)).unwrap();
        o
    };
    let retype = |fix: Option<Value>| {
        let migrations: Vec<Value> = [json!({ "action": "retype", "to": "new_pool" })].into_iter().chain(fix).collect();
        set(json!({ "changes": [ { "op": "delete_object_type", "name": "old_pool", "migrations": migrations } ] }))
    };
    let o = world();
    let plan = o.schema_plan(&admin(), &retype(None)).unwrap();
    assert!(plan.valid && !plan.applicable(), "{plan:?}");
    assert_eq!(
        plan.needs_migration,
        vec![
            "1 old_pool entities move values into new_pool.replicas that are not int of at least 1: \
             add set_default, convert or drop_values"
        ]
    );
    assert!(o.schema_apply(&ctx(), retype(None)).is_err());
    assert_eq!(prop_of(&o, "old_pool:a", "replicas"), Some(json!(-5)));
    // A default that does not fit the target kind is refused as well.
    let unfit = retype(Some(json!({ "action": "set_default", "property": "replicas", "value": 0 })));
    let plan = o.schema_plan(&admin(), &unfit).unwrap();
    assert_eq!(plan.errors, vec!["set_default: 0 does not fit new_pool.replicas (int of at least 1)"]);
    // A default attached to the change (its kind is the deleted type) resolves them...
    let plan =
        o.schema_apply(&ctx(), retype(Some(json!({ "action": "set_default", "property": "replicas", "value": 1 }))));
    assert!(plan.unwrap().plan.warnings.iter().all(|w| !w.contains("matches no affected data")));
    assert_eq!(prop_of(&o, "new_pool:a", "replicas"), Some(json!(1)));
    assert_eq!(prop_of(&o, "new_pool:b", "replicas"), Some(json!(4)), "values that fit move as they are");
    // ...and so does drop_values on the target kind.
    let o = world();
    o.schema_apply(
        &ctx(),
        retype(Some(json!({ "action": "drop_values", "kind": "new_pool", "property": "replicas" }))),
    )
    .unwrap();
    assert_eq!((prop_of(&o, "new_pool:a", "replicas"), prop_of(&o, "new_pool:b", "replicas")), (None, Some(json!(4))));
}

#[test]
fn renames_judge_the_values_they_move_under_the_new_definition() {
    // A kind rename carries values stored before a range was declared:
    // they move unjudged (D6), and the plan says so.
    let pool = |key: &str, replicas: i64| Entity {
        kind: "pool".into(),
        id: format!("pool:{key}"),
        ..stored_service(key, Some(replicas))
    };
    let mut s = Schema::enterprise();
    s.extend_toml("[object_types.pool]\nproperties.replicas = { type = 'int', min = 1 }\n").unwrap();
    let store = Arc::new(Seeded(MemoryStore::default(), vec![pool("a", -5), pool("b", 3)]));
    let o = Ontology::open(s, store, OntologyOptions::default()).unwrap();
    let rename = set(json!({ "changes": [ { "op": "rename_object_type", "from": "pool", "to": "fleet" } ] }));
    let plan = o.schema_plan(&admin(), &rename).unwrap();
    assert!(plan.applicable(), "{plan:?}");
    assert!(
        plan.warnings.iter().any(|w| w.starts_with(
            "1 pool entities move values into fleet.replicas that are not int of at least 1; they were stored before that rule"
        )),
        "{:?}",
        plan.warnings
    );
    o.schema_apply(&ctx(), rename).unwrap();
    assert_eq!(prop_of(&o, "fleet:a", "replicas"), Some(json!(-5)));
    // A property renamed into a stricter definition breaks values that fit
    // where they were stored: those need a migration.
    let o = Ontology::in_memory({
        let mut s = Schema::enterprise();
        s.extend_toml("[object_types.pool]\nproperties.replicas = { type = 'int' }\n").unwrap();
        s
    });
    o.upsert(&ctx(), EntityInput::new("pool", "a", "A").prop("replicas", -5)).unwrap();
    let stricter = set(json!({ "changes": [
        { "op": "rename_property", "object_type": "pool", "from": "replicas", "to": "instances" },
        { "op": "put_property", "object_type": "pool", "name": "instances", "def": { "type": "int", "min": 1 } } ] }));
    let plan = o.schema_plan(&admin(), &stricter).unwrap();
    assert_eq!(
        plan.needs_migration,
        vec![
            "1 pool entities move values into pool.instances that are not int of at least 1: \
             add set_default, convert or drop_values"
        ],
        "{plan:?}"
    );
}

// ── the writer fence (D8) ────────────────────────────────────────────────

fn open_memory(schema: Schema, opts: OntologyOptions) -> (Ontology, Arc<MemoryStore>) {
    let store = Arc::new(MemoryStore::default());
    let o = Ontology::open(schema, store.clone(), opts).unwrap();
    (o, store)
}

fn refused_as_older_writer(e: &Error) -> bool {
    matches!(e, Error::Unavailable(m) if m.contains("newer onto-intelli"))
}

#[test]
fn committing_typed_declarations_raises_the_memory_store_fence() {
    let (o, store) = open_memory(Schema::enterprise(), OntologyOptions::default());
    assert_eq!(store.min_writer().unwrap(), 0);
    o.schema_apply(&ctx(), unique_email()).unwrap();
    assert_eq!(store.min_writer().unwrap(), TYPED_WRITER);
    // Removing the declarations later never lowers it: that is the operator's step.
    let drop = set(json!({ "changes": [ { "op": "put_object_type", "name": "account", "def": {
        "properties": { "email": { "type": "string" } } } } ] }));
    o.schema_apply(&ctx(), drop).unwrap();
    assert!(!o.schema().uses_typed_features());
    assert_eq!(store.min_writer().unwrap(), TYPED_WRITER);
}

#[test]
fn a_memory_store_that_needs_a_newer_writer_refuses_writes() {
    let (o, store) = open_memory(Schema::enterprise(), OntologyOptions::default());
    store.set_min_writer(WRITER_VERSION + 1);
    let e = o.upsert(&ctx(), EntityInput::new("service", "s", "S")).unwrap_err();
    assert!(refused_as_older_writer(&e), "{e:?}");
    let e = o.schema_apply(&ctx(), plain_change()).unwrap_err();
    assert!(refused_as_older_writer(&e), "{e:?}");
    let row = Entity {
        id: "service:t".into(),
        kind: "service".into(),
        workspace: "default".into(),
        title: "T".into(),
        state: None,
        props: Map::new(),
        aliases: Vec::new(),
        provenance: None,
        created_at: 1,
        updated_at: 1,
        revision: 1,
    };
    let e = store.bulk_import(&[row], &[]).unwrap_err();
    assert!(refused_as_older_writer(&e), "{e:?}");
    // The manual rollback step lets this build write again.
    store.set_min_writer(WRITER_VERSION);
    o.upsert(&ctx(), EntityInput::new("service", "s", "S")).unwrap();
}

#[test]
fn a_schema_without_typed_declarations_never_raises_the_fence() {
    let (o, store) = open_memory(Schema::enterprise(), OntologyOptions::default());
    o.schema_apply(&ctx(), plain_change()).unwrap();
    o.upsert(&ctx(), EntityInput::new("service", "s", "S")).unwrap();
    let undo = o.schema_undo(&ctx(), o.schema_version(), Vec::new(), false).unwrap();
    assert!(undo.applied.is_some());
    assert_eq!(store.min_writer().unwrap(), 0);
}

#[test]
fn change_sets_that_declare_typed_fields_need_the_typed_writer() {
    for (change, typed) in [
        (json!({ "op": "put_property", "object_type": "service", "name": "d", "def": { "type": "date" } }), true),
        (json!({ "op": "put_object_type", "name": "x", "def": { "closed": true } }), true),
        (json!({ "op": "put_link_type", "name": "r", "def": { "from": ["a"], "to": ["b"], "card": "0..1" } }), true),
        (
            json!({ "op": "put_interface", "name": "i", "def": { "properties": { "n": { "type": "int", "max": 3 } } } }),
            true,
        ),
        (
            json!({ "op": "put_shape", "name": "s", "def": { "target": "service",
                "properties": [ { "path": "prop.d", "datatype": "date" } ] } }),
            true,
        ),
        (json!({ "op": "put_property", "object_type": "service", "name": "s", "def": { "type": "string" } }), false),
        (json!({ "op": "put_object_type", "name": "x", "def": { "description": "X" } }), false),
        (json!({ "op": "delete_property", "object_type": "service", "name": "launch" }), false),
    ] {
        let s = set(json!({ "changes": [change.clone()] }));
        assert_eq!(s.min_writer(), typed.then_some(TYPED_WRITER), "{change}");
    }
}

#[test]
fn filing_a_typed_proposal_raises_the_fence_before_it_is_approved() {
    let (o, store) = open_memory(Schema::enterprise(), OntologyOptions::default());
    let propose = |title: &str, change_set: SchemaChangeSet| {
        let input = ProposalInput { title: title.into(), rationale: String::new(), change_set, source: None };
        o.propose_schema(&ctx(), input).unwrap()
    };
    propose("A runbook link", plain_change());
    assert_eq!(store.min_writer().unwrap(), 0, "a proposal without typed declarations leaves it alone");
    let filed = propose("One account per email", unique_email());
    assert_eq!(filed.proposal.change_set.min_writer(), Some(TYPED_WRITER));
    assert_eq!(o.schema_version(), 1, "nothing is applied yet");
    assert_eq!(store.min_writer().unwrap(), TYPED_WRITER, "an older build would drop `unique` from the proposal");
}

#[test]
fn the_first_version_raises_the_fence_when_the_configuration_is_typed() {
    let mut schema = Schema::enterprise();
    schema
        .extend_toml("[object_types.person]\nunique = [['email']]\nproperties.email = { type = 'string' }\n")
        .unwrap();
    let (o, store) = open_memory(schema, OntologyOptions::default());
    assert_eq!(o.schema_version(), 1);
    assert_eq!(store.min_writer().unwrap(), TYPED_WRITER);
}

#[test]
fn reverting_to_a_typed_version_raises_the_fence() {
    let (o, store) = open_memory(Schema::enterprise(), OntologyOptions::default());
    o.schema_apply(&ctx(), unique_email()).unwrap();
    let typed = o.schema_version();
    let undone = o.schema_undo(&ctx(), typed, Vec::new(), false).unwrap();
    assert!(undone.applied.is_some() && !o.schema().uses_typed_features());
    store.set_min_writer(1);
    o.schema_revert(&ctx(), typed, Vec::new(), false).unwrap();
    assert!(o.schema().uses_typed_features());
    assert_eq!(store.min_writer().unwrap(), TYPED_WRITER);
}

#[test]
fn config_mode_records_typed_files_behind_the_fence() {
    let store = Arc::new(MemoryStore::default());
    let opts = || OntologyOptions { schema_mode: SchemaMode::Config, ..Default::default() };
    drop(Ontology::open(Schema::enterprise(), store.clone(), opts()).unwrap());
    assert_eq!(store.min_writer().unwrap(), 0);
    let mut files = Schema::enterprise();
    files.extend_toml("[object_types.service]\ninstruction = 'One per deployable unit.'\n").unwrap();
    let o = Ontology::open(files, store.clone(), opts()).unwrap();
    assert!(o.schema().uses_typed_features(), "the files are in force");
    assert_eq!(store.min_writer().unwrap(), TYPED_WRITER, "raised with the recorded files");
    // Writes go on: this build is the writer the fence asks for.
    o.apply(&ctx(), vec![Mutation::Upsert(EntityInput::new("service", "s", "S"))]).unwrap();
}

// ── PostgreSQL ───────────────────────────────────────────────────────────

#[cfg(feature = "postgres")]
mod pg {
    use onto_core::store::postgres::tenant_schema;

    use super::*;
    use crate::common::TestTenant;

    /// Run SQL on the tenant's schema (`%S%` names it), outside the store.
    fn exec(pg: &TestTenant, body: &str) {
        let schema = format!("\"{}\"", tenant_schema("onto_", &pg.tenant).unwrap());
        let body = body.replace("%S%", &schema);
        let url = pg.url.clone();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let pool = onto_core::sqlx::PgPool::connect(&url).await.unwrap();
            onto_core::sqlx::raw_sql(onto_core::sqlx::AssertSqlSafe(body)).execute(&pool).await.unwrap();
            pool.close().await;
        });
    }

    #[test]
    fn committing_a_unique_tuple_raises_the_tenant_fence() {
        let Some(pg) = TestTenant::new("typed_fence") else { return };
        let o = pg.open(Schema::enterprise(), OntologyOptions::default());
        o.schema_apply(&ctx(), plain_change()).unwrap();
        assert_eq!(o.store().min_writer().unwrap(), 0, "an ordinary change leaves it alone");
        o.schema_apply(&ctx(), unique_email()).unwrap();
        assert_eq!(o.store().min_writer().unwrap(), TYPED_WRITER);
        // Another process of this build reads the typed head and writes on.
        let other = pg.open(Schema::enterprise(), OntologyOptions::default());
        assert!(other.schema().uses_typed_features());
        other.upsert(&ctx(), EntityInput::new("account", "ada", "Ada").prop("email", "ada@x.test")).unwrap();
    }

    #[test]
    fn a_tenant_fenced_above_this_build_refuses_writes() {
        let Some(pg) = TestTenant::new("typed_refuse") else { return };
        let o = pg.open(Schema::enterprise(), OntologyOptions::default());
        o.schema_apply(&ctx(), unique_email()).unwrap();
        exec(&pg, &format!("UPDATE %S%.head SET min_writer = {}", WRITER_VERSION + 1));
        let e = o.upsert(&ctx(), EntityInput::new("service", "s", "S")).unwrap_err();
        assert!(refused_as_older_writer(&e), "{e:?}");
        let e = o.schema_apply(&ctx(), plain_change()).unwrap_err();
        assert!(refused_as_older_writer(&e), "{e:?}");
        // The documented manual step, after the typed declarations are gone.
        exec(&pg, "UPDATE %S%.head SET min_writer = 1");
        o.upsert(&ctx(), EntityInput::new("service", "s", "S")).unwrap();
        assert_eq!(o.store().min_writer().unwrap(), 1);
    }
}
