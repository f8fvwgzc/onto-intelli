//! The typed ontology (docs/design/TYPED.md). Stage 1: what the new
//! declarations leave alone (built-in packages, documents stored before
//! them), the `date` type where the code coerces and compares by type,
//! replays that move values stored before a rule (D6), and the writer fence
//! (D8). Stage 2: the write judge, per mutation on what a write changes (D3)
//! and at the end of the commit (D5), with replays left to the older checks
//! (D6) and refusals that name only what the writer may read (D10). On the
//! in-memory store and on PostgreSQL (`pg`, when a test database is set; see
//! `common`).

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use onto_core::action_types::ApplyOptions;
use onto_core::explorer::{ExploreSpec, Filter, FilterOp};
use onto_core::live_schema::{SchemaMode, diff, fingerprint};
use onto_core::proposals::ProposalInput;
use onto_core::schema::{PACKAGES, PropertyDef, TYPED_WRITER};
use onto_core::store::{MemoryStore, Snapshot, Store, StoreStats, VersionRecord, WRITER_VERSION, WriteBatch};
use onto_core::{
    ActionContext, Entity, EntityInput, EntityPatch, Error, Event, EventFilter, Link, LinkInput, Mutation, Ontology,
    OntologyOptions, Principal, Provenance, Schema, SchemaChangeSet, SheetMapping,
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

/// Built-in packages written for the typed ontology, which use its
/// declarations by design (`builtin:code-graph`, docs/design/TYPED.md
/// section 10). Every other package predates it and must not change.
const TYPED_PACKAGES: [&str; 1] = ["code-graph"];

#[test]
fn builtin_packages_serialize_without_any_typed_key() {
    for (name, schema) in builtin_schemas() {
        let doc = serde_json::to_value(&schema).unwrap();
        if TYPED_PACKAGES.contains(&name) {
            // Its typed keys are all its own: the packages it layers on
            // still hold none.
            let text = onto_core::schema::builtin_package(name).unwrap();
            let own: toml::Table = toml::from_str(text).unwrap();
            let declares = |section: &str, n: &str| own.get(section).and_then(|s| s.get(n)).is_some();
            let keys = typed_keys(&doc);
            assert!(!keys.is_empty() && schema.uses_typed_features(), "package {name}");
            for key in keys {
                let mut path = key.split('.');
                let (section, owner) = (path.next().unwrap_or_default(), path.next().unwrap_or_default());
                assert!(declares(section, owner), "package {name}: {key} is not its own");
            }
        } else {
            assert_eq!(typed_keys(&doc), Vec::<String>::new(), "package {name}");
            assert!(!schema.uses_typed_features(), "package {name}");
        }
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

/// A memory store that opens holding `.1` and `.2`: objects and links
/// stored before the schema in force, which no write of this build judged
/// (a config-mode file change that adds a range leaves such data, for one).
struct Seeded(MemoryStore, Vec<Entity>, Vec<Link>);

impl Store for Seeded {
    fn load(&self) -> onto_core::Result<Snapshot> {
        Ok(Snapshot { entities: self.1.clone(), links: self.2.clone(), ..Default::default() })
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
    let store = Arc::new(Seeded(MemoryStore::default(), legacy, Vec::new()));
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
    let store = Arc::new(Seeded(MemoryStore::default(), vec![pool("a", -5), pool("b", 3)], Vec::new()));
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

#[test]
fn a_moved_value_that_an_older_rule_refuses_needs_a_migration_not_a_warning() {
    // An enum value no longer listed (a config-mode change narrowed the
    // values, and config mode checks no data) was not stored before a typed
    // rule: the replay refuses it too, so the move needs a migration.
    let o = legacy_world(
        "[object_types.pool]\nproperties.status = { type = 'enum', values = ['up', 'down'] }\n",
        vec![stored("pool", "a", json!({ "status": "retired" })), stored("pool", "b", json!({ "status": "up" }))],
        Vec::new(),
    );
    let rename = |migrations: Value| {
        set(json!({ "changes": [ { "op": "rename_object_type", "from": "pool", "to": "fleet" } ],
            "migrations": migrations }))
    };
    let plan = o.schema_plan(&admin(), &rename(json!([]))).unwrap();
    assert_eq!(
        plan.needs_migration,
        vec![
            "1 pool entities move values into fleet.status that are not one of up|down: \
             add set_default, convert or drop_values"
        ],
        "{plan:?}"
    );
    assert!(!plan.warnings.iter().any(|w| w.contains("stored before that rule")), "{:?}", plan.warnings);
    // drop_values resolves it, as it does any value that no longer fits.
    let dropped = rename(json!([{ "action": "drop_values", "property": "status" }]));
    assert!(o.schema_plan(&admin(), &dropped).unwrap().applicable());
    o.schema_apply(&ctx(), dropped).unwrap();
    assert_eq!((prop_of(&o, "fleet:a", "status"), prop_of(&o, "fleet:b", "status")), (None, Some(json!("up"))));
}

// ── the write judge (D3, D5, D6, D10; sections 4.3 to 4.6) ───────────────

/// An ontology on `toml` alone (no built-in package).
fn world(toml: &str) -> Ontology {
    Ontology::in_memory(Schema::from_toml(toml).expect("schema"))
}

/// `toml`, opened over objects and links stored before it was in force.
fn legacy_world(toml: &str, entities: Vec<Entity>, links: Vec<Link>) -> Ontology {
    let store = Arc::new(Seeded(MemoryStore::default(), entities, links));
    Ontology::open(Schema::from_toml(toml).expect("schema"), store, OntologyOptions::default()).unwrap()
}

fn object(props: Value) -> Map<String, Value> {
    props.as_object().cloned().unwrap_or_default()
}

/// A stored object of `kind`, holding `props`.
fn stored(kind: &str, key: &str, props: Value) -> Entity {
    Entity { id: format!("{kind}:{key}"), kind: kind.into(), props: object(props), ..stored_service(key, None) }
}

/// A stored link, holding `props`.
fn stored_link(from: &str, rel: &str, to: &str, props: Value) -> Link {
    Link {
        from: from.into(),
        rel: rel.into(),
        to: to.into(),
        props: object(props),
        workspace: "default".into(),
        created_at: 1,
    }
}

/// A link write carrying `props`.
fn link_with(from: &str, rel: &str, to: &str, props: Value) -> Mutation {
    Mutation::Link(LinkInput { from: from.into(), rel: rel.into(), to: to.into(), props: object(props) })
}

fn upsert(input: EntityInput) -> Mutation {
    Mutation::Upsert(input)
}

/// The check name of a refused write.
fn check_of<T: std::fmt::Debug>(r: onto_core::Result<T>) -> String {
    let e = r.expect_err("the write is refused");
    e.check().unwrap_or_else(|| panic!("no check name: {e}")).to_string()
}

#[test]
fn value_rules_judge_only_the_values_a_write_changes() {
    let mut ranged = replica_schema();
    ranged.extend_toml("[object_types.service]\nproperties.replicas = { type = 'int', min = 1 }\n").unwrap();
    let store = Arc::new(Seeded(MemoryStore::default(), vec![stored_service("a", Some(-5))], Vec::new()));
    let o = Ontology::open(ranged, store, OntologyOptions::default()).unwrap();
    // Re-sending a value stored before the range is not this write's business (D3)...
    o.upsert(&ctx(), EntityInput::new("service", "a", "Renamed").prop("replicas", -5)).unwrap();
    assert_eq!(o.get(&admin(), "service:a").unwrap().title, "Renamed");
    // ...nor is a value that fill_only leaves out...
    let fill = EntityInput { fill_only: true, ..EntityInput::new("service", "a", "A").prop("replicas", -9) };
    o.upsert(&ctx(), fill).unwrap();
    assert_eq!(prop_of(&o, "service:a", "replicas"), Some(json!(-5)));
    // ...but a value the write changes is, through an upsert or a patch...
    assert_eq!(check_of(o.upsert(&ctx(), EntityInput::new("service", "a", "A").prop("replicas", -6))), "bad_value");
    let patch = EntityPatch { id: "service:a".into(), props: object(json!({ "replicas": 0 })), ..Default::default() };
    assert_eq!(check_of(o.patch(&ctx(), patch)), "bad_value");
    // ...and so is every value of an object the write creates.
    assert_eq!(check_of(o.upsert(&ctx(), EntityInput::new("service", "b", "B").prop("replicas", -5))), "bad_value");
    // A check older than the typed ontology keeps its text, without a check name.
    let e = o.upsert(&ctx(), EntityInput::new("service", "a", "A").prop("replicas", "many")).unwrap_err();
    assert_eq!(e.to_string(), r#"invalid: service.replicas must be int of at least 1, got "many""#);
    assert_eq!(prop_of(&o, "service:a", "replicas"), Some(json!(-5)), "nothing refused was written");
}

#[test]
fn strict_refuses_a_write_with_several_faults_for_the_same_one_as_before() {
    let strict = OntologyOptions { strict: true, ..Default::default() };
    let legacy = vec![stored("service", "old", json!({ "legacy": 1 }))];
    let o =
        Ontology::open(replica_schema(), Arc::new(Seeded(MemoryStore::default(), legacy, Vec::new())), strict).unwrap();
    // Each property is judged by name, then by value, in the map's order...
    let e =
        o.upsert(&ctx(), EntityInput::new("service", "a", "A").prop("replicas", "many").prop("zzz", 1)).unwrap_err();
    assert_eq!(e.to_string(), r#"invalid: service.replicas must be int, got "many""#);
    let e =
        o.upsert(&ctx(), EntityInput::new("service", "a", "A").prop("aaa", 1).prop("replicas", "many")).unwrap_err();
    assert_eq!(e.to_string(), "invalid: unknown property service.aaa (strict schema)");
    // ...and strict names every property a write sends, even one it leaves as stored.
    let e = o.upsert(&ctx(), EntityInput::new("service", "old", "Old").prop("legacy", 1)).unwrap_err();
    assert_eq!(e.to_string(), "invalid: unknown property service.legacy (strict schema)");
}

/// Accounts (an enforced unique email, a required handle), a subtype, and
/// cases unique by `(tracker, number)`.
const ACCOUNTS: &str = r#"
[object_types.account]
unique = [["email"]]
properties.email = { type = "string" }
properties.handle = { type = "string", required = true }

[object_types.admin_account]
extends = "account"

[object_types.case]
unique = [["tracker", "number"]]
properties.tracker = { type = "string" }
properties.number = { type = "int" }

[object_types.release]
unique = [["shipped"]]
properties.shipped = { type = "timestamp" }
"#;

fn account(key: &str, email: impl Into<Value>) -> EntityInput {
    EntityInput::new("account", key, key).prop("handle", key).prop("email", email)
}

#[test]
fn an_update_may_not_remove_a_required_property() {
    let o = legacy_world(ACCOUNTS, vec![stored("account", "legacy", json!({ "email": "old@x.test" }))], Vec::new());
    o.upsert(&ctx(), account("ada", "ada@x.test")).unwrap();
    // A null...
    let e = o.upsert(&ctx(), EntityInput::new("account", "ada", "ada").prop("handle", Value::Null)).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: account.handle is required, so this write may not remove it [check: required_removed]"
    );
    // ...a patch's unset...
    let unset = EntityPatch { id: "account:ada".into(), unset: vec!["handle".into()], ..Default::default() };
    assert_eq!(check_of(o.patch(&ctx(), unset)), "required_removed");
    // ...and a replace that leaves it out are refused alike.
    let replace = EntityInput { replace: true, ..EntityInput::new("account", "ada", "ada").prop("email", "a@y.test") };
    assert_eq!(check_of(o.upsert(&ctx(), replace)), "required_removed");
    assert_eq!(prop_of(&o, "account:ada", "handle"), Some(json!("ada")));
    // A replace that keeps it may drop an optional property.
    let keep = EntityInput { replace: true, ..EntityInput::new("account", "ada", "ada").prop("handle", "ada") };
    o.upsert(&ctx(), keep).unwrap();
    assert_eq!(prop_of(&o, "account:ada", "email"), None);
    // An object that already lacked it can still be written (D3).
    o.upsert(&ctx(), EntityInput::new("account", "legacy", "Legacy").prop("email", "new@x.test")).unwrap();
    // A create needs it, with the text it always had.
    let e = o.upsert(&ctx(), EntityInput::new("account", "bo", "Bo")).unwrap_err();
    assert_eq!((e.to_string().as_str(), e.check()), ("invalid: account.handle is required", None));
}

#[test]
fn a_commit_is_judged_against_what_was_stored_not_its_own_earlier_writes() {
    let mut ranged = replica_schema();
    ranged.extend_toml("[object_types.service]\nproperties.replicas = { type = 'int', min = 1 }\n").unwrap();
    let store = Arc::new(Seeded(MemoryStore::default(), vec![stored_service("a", Some(-5))], Vec::new()));
    let o = Ontology::open(ranged, store, OntologyOptions::default()).unwrap();
    let replicas = |key: &str, n: i64| upsert(EntityInput::new("service", key, key).prop("replicas", n));
    // A legacy value changed and restored in one commit is the stored value (D3)...
    o.apply(&ctx(), vec![replicas("a", 3), replicas("a", -5)]).unwrap();
    assert_eq!(prop_of(&o, "service:a", "replicas"), Some(json!(-5)));
    // ...one changed again to another value that does not fit is not...
    assert_eq!(check_of(o.apply(&ctx(), vec![replicas("a", 3), replicas("a", -6)])), "bad_value");
    // ...and every write to an object the commit creates is judged whole.
    assert_eq!(check_of(o.apply(&ctx(), vec![replicas("b", 2), replicas("b", -5)])), "bad_value");
    assert!(o.get(&admin(), "service:b").is_err(), "the commit is refused whole");

    let o = legacy_world(ACCOUNTS, vec![stored("account", "legacy", json!({ "email": "old@x.test" }))], Vec::new());
    let unset =
        |id: &str| Mutation::Patch(EntityPatch { id: id.into(), unset: vec!["handle".into()], ..Default::default() });
    // A required property the stored object lacked may be given and taken
    // back in one commit...
    let given = upsert(EntityInput::new("account", "legacy", "Legacy").prop("handle", "legacy"));
    o.apply(&ctx(), vec![given, unset("account:legacy")]).unwrap();
    assert_eq!(prop_of(&o, "account:legacy", "handle"), None);
    // ...but one the commit's own create gave the object may not be taken.
    let created = vec![upsert(account("ada", "ada@x.test")), unset("account:ada")];
    assert_eq!(check_of(o.apply(&ctx(), created)), "required_removed");
    // Deleting and re-creating an object in one commit judges the new one whole.
    o.upsert(&ctx(), account("bo", "bo@x.test")).unwrap();
    let delete = Mutation::Delete(onto_core::EntityRef { id: "account:bo".into() });
    let reborn = upsert(EntityInput::new("account", "bo", "Bo").prop("email", "bo@x.test"));
    let e = o.apply(&ctx(), vec![delete, reborn]).unwrap_err();
    assert_eq!(e.to_string(), "invalid: account.handle is required");
}

/// A closed type with an interface, a subtype that inherits `closed`, and
/// an open type.
const VAULTS: &str = r#"
[interfaces.labelled]
properties.label = { type = "string" }

[object_types.vault]
closed = true
implements = ["labelled"]
properties.code = { type = "string" }

[object_types.safe]
extends = "vault"

[object_types.shelf]
"#;

#[test]
fn closed_types_refuse_properties_they_do_not_declare() {
    let o = legacy_world(VAULTS, vec![stored("vault", "old", json!({ "color": "red" }))], Vec::new());
    // Its own and its interfaces' properties, and the row-access ones.
    let declared = EntityInput::new("vault", "v", "V")
        .prop("code", "1234")
        .prop("label", "Main")
        .prop("visibility", "restricted")
        .prop("acl", json!(["ada"]));
    o.upsert(&ctx(), declared).unwrap();
    let e = o.upsert(&ctx(), EntityInput::new("vault", "v", "V").prop("color", "red")).unwrap_err();
    assert_eq!(e.to_string(), "invalid: vault.color is not declared, and vault is closed [check: undeclared_property]");
    // A subtype of a closed type is closed.
    o.upsert(&ctx(), EntityInput::new("safe", "s", "S").prop("code", "1")).unwrap();
    assert_eq!(
        check_of(o.upsert(&ctx(), EntityInput::new("safe", "s", "S").prop("color", "red"))),
        "undeclared_property"
    );
    // An open type takes anything.
    o.upsert(&ctx(), EntityInput::new("shelf", "x", "X").prop("color", "red")).unwrap();
    // A legacy value re-sent as it is stored is not judged (D3); a changed one is.
    o.upsert(&ctx(), EntityInput::new("vault", "old", "Old").prop("color", "red").prop("code", "9")).unwrap();
    let changed = EntityInput::new("vault", "old", "Old").prop("color", "blue");
    assert_eq!(check_of(o.upsert(&ctx(), changed)), "undeclared_property");
    // strict keeps its own refusal, with its text.
    let strict = OntologyOptions { strict: true, ..Default::default() };
    let (o, _) = open_memory(Schema::from_toml(VAULTS).unwrap(), strict);
    let e = o.upsert(&ctx(), EntityInput::new("vault", "v", "V").prop("color", "red")).unwrap_err();
    assert_eq!(e.to_string(), "invalid: unknown property vault.color (strict schema)");
}

/// A closed link type with a required and an optional property, an open
/// one with a ranged property, and provenance link types.
const TEAMS: &str = r#"
[object_types.person]
[object_types.team]
[object_types.note]

[link_types.member_of]
from = ["person"]
to = ["team"]
closed = true
properties.since = { type = "date" }
properties.role = { type = "enum", values = ["lead", "member"], required = true }

[link_types.mentions]
from = ["note"]
properties.weight = { type = "float", min = 0, max = 1 }

[link_types.derived_from]
provenance = true
closed = true

[link_types.generated_by]
provenance = true
properties.run = { type = "string", required = true }
"#;

#[test]
fn link_properties_are_judged_after_the_no_op_check() {
    let objects = vec![
        stored("person", "ada", json!({})),
        stored("person", "bo", json!({})),
        stored("team", "core", json!({})),
        stored("note", "src", json!({})),
        stored("note", "run", json!({})),
    ];
    let legacy = vec![stored_link("person:bo", "member_of", "team:core", json!({ "role": "boss" }))];
    let o = legacy_world(TEAMS, objects, legacy);
    let write = |from: &str, props: Value| o.apply(&ctx(), vec![link_with(from, "member_of", "team:core", props)]);
    write("person:ada", json!({ "role": "lead", "since": "2026-01-31" })).unwrap();
    for (props, check) in [
        (json!({ "role": "boss" }), "bad_value"),
        (json!({ "role": "lead", "since": "2026-02-30" }), "bad_value"),
        (json!({ "since": "2026-01-31" }), "required_missing"),
        (json!({ "role": "lead", "weight": 1 }), "undeclared_property"),
    ] {
        assert_eq!(check_of(write("person:ada", props.clone())), check, "{props}");
    }
    let e = o.link(&ctx(), "person:ada", "member_of", "team:core").unwrap_err();
    assert_eq!(e.to_string(), "invalid: link member_of.role is required [check: required_missing]");
    let e = write("person:ada", json!({ "role": "chief" })).unwrap_err();
    assert_eq!(
        e.to_string(),
        r#"invalid: link member_of.role must be one of lead|member, got "chief" [check: bad_value]"#
    );
    // Re-sending a legacy link as it is stored is a no-op, not a refusal;
    // changing its properties is judged.
    let revision = o.revision();
    write("person:bo", json!({ "role": "boss" })).unwrap();
    assert_eq!(o.revision(), revision, "nothing was written");
    assert_eq!(check_of(write("person:bo", json!({ "role": "chief" }))), "bad_value");
    // An open link type takes undeclared names and judges declared ones.
    let mention = |props: Value| o.apply(&ctx(), vec![link_with("note:src", "mentions", "person:ada", props)]);
    mention(json!({ "weight": 0.5, "context": "standup" })).unwrap();
    assert_eq!(check_of(mention(json!({ "weight": 2 }))), "bad_value");
    // Provenance edges carry no properties: a closed provenance link type
    // still gets its edge, one that requires a property gets none, and the
    // write goes through either way.
    let provenance = Provenance {
        source: "manual".into(),
        derived_from: vec!["note:src".into()],
        generated_by: Some("note:run".into()),
        ..Default::default()
    };
    o.upsert(&ctx(), EntityInput { provenance: Some(provenance), ..EntityInput::new("note", "out", "Out") }).unwrap();
    let edges: Vec<String> =
        o.neighbors(&admin(), "note:out", None).unwrap().iter().map(|(rel, e)| format!("{rel} {}", e.id)).collect();
    assert_eq!(edges, vec!["derived_from note:src"]);
}

#[test]
fn unique_tuples_are_judged_over_the_whole_commit() {
    let duplicates = vec![
        stored("account", "x1", json!({ "email": "dup@x.test", "handle": "x1" })),
        stored("account", "x2", json!({ "email": "dup@x.test", "handle": "x2" })),
    ];
    let o = legacy_world(ACCOUNTS, duplicates, Vec::new());
    o.upsert(&ctx(), account("ada", "ada@x.test")).unwrap();
    // Across commits...
    let e = o.upsert(&ctx(), account("bo", "ada@x.test")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: account:bo and account:ada share unique (email) of account [check: unique_conflict]"
    );
    // ...and within one.
    let both = vec![upsert(account("cy", "cy@x.test")), upsert(account("di", "cy@x.test"))];
    assert_eq!(check_of(o.apply(&ctx(), both)), "unique_conflict");
    assert!(o.get(&admin(), "account:cy").is_err(), "the commit is refused whole");
    // Two objects may swap their values in one write.
    o.upsert(&ctx(), account("bo", "bo@x.test")).unwrap();
    o.apply(&ctx(), vec![upsert(account("ada", "bo@x.test")), upsert(account("bo", "ada@x.test"))]).unwrap();
    assert_eq!(prop_of(&o, "account:ada", "email"), Some(json!("bo@x.test")));
    // Values compare case-sensitively.
    o.upsert(&ctx(), account("cy", "BO@x.test")).unwrap();
    // A missing or null member exempts the tuple.
    let unset = vec![
        upsert(account("e1", Value::Null)),
        upsert(EntityInput::new("account", "e2", "e2").prop("handle", "e2")),
        upsert(account("e3", Value::Null)),
    ];
    o.apply(&ctx(), unset).unwrap();
    let case = |key: &str| EntityInput::new("case", key, key).prop("tracker", "jira");
    o.apply(&ctx(), vec![upsert(case("c1")), upsert(case("c2"))]).unwrap();
    o.upsert(&ctx(), case("c1").prop("number", 7)).unwrap();
    assert_eq!(check_of(o.upsert(&ctx(), case("c2").prop("number", 7))), "unique_conflict");
    // Another workspace is another scope.
    o.upsert(&ActionContext::new(admin(), "other"), account("eve", "ada@x.test")).unwrap();
    // Duplicates stored before the tuple bind no write that leaves it alone (D3).
    o.upsert(&ctx(), account("x1", "dup@x.test").prop("handle", "x1-renamed")).unwrap();
    assert_eq!(check_of(o.upsert(&ctx(), account("ada", "dup@x.test"))), "unique_conflict");
}

#[test]
fn unique_tuples_cover_subtypes_and_compare_instants() {
    let o = world(ACCOUNTS);
    o.upsert(&ctx(), account("ada", "ada@x.test")).unwrap();
    let root = EntityInput::new("admin_account", "root", "Root").prop("handle", "root").prop("email", "ada@x.test");
    let e = o.upsert(&ctx(), root).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: admin_account:root and account:ada share unique (email) of account [check: unique_conflict]"
    );
    // A timestamp compares as an instant: 2026-01-01 is its epoch milliseconds.
    o.upsert(&ctx(), EntityInput::new("release", "r1", "R1").prop("shipped", "2026-01-01")).unwrap();
    let same = EntityInput::new("release", "r2", "R2").prop("shipped", 1_767_225_600_000_i64);
    assert_eq!(check_of(o.upsert(&ctx(), same)), "unique_conflict");
    o.upsert(&ctx(), EntityInput::new("release", "r2", "R2").prop("shipped", "2026-01-02T00:00:00Z")).unwrap();
}

#[test]
fn unique_refusals_name_only_objects_the_writer_may_read() {
    let o = world(ACCOUNTS);
    let hidden = account("boss", "boss@x.test").prop("visibility", "restricted").prop("acl", json!(["person:boss"]));
    o.upsert(&ctx(), hidden).unwrap();
    let eve = ActionContext::new(Principal::member("eve", "default"), "default");
    let e = o.upsert(&eve, account("eve", "boss@x.test")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: account:eve and another object you cannot read share unique (email) of account \
         [check: unique_conflict]"
    );
    // An admin may read it, and is told which.
    let e = o.upsert(&ctx(), account("ada", "boss@x.test")).unwrap_err();
    assert!(e.to_string().contains("account:ada and account:boss share"), "{e}");
}

#[test]
fn an_empty_unique_tuple_in_a_schema_built_in_code_binds_nothing() {
    // Compile refuses an empty tuple; a schema an embedder builds in code
    // and opens without compiling may still hold one.
    let mut schema = Schema::from_toml(ACCOUNTS).unwrap();
    schema.object_types.get_mut("case").expect("case").unique.insert(0, Vec::new());
    let o = Ontology::in_memory(schema);
    let case = |key: &str| upsert(EntityInput::new("case", key, key).prop("tracker", "jira").prop("number", 1));
    o.apply(&ctx(), vec![case("c1")]).unwrap();
    // The type's other tuples still bind.
    assert_eq!(check_of(o.apply(&ctx(), vec![case("c2")])), "unique_conflict");
}

/// Tickets that belong to exactly one project (at most two per project),
/// have at most one watcher, one assignee that a new one replaces, and
/// people with at most two peers.
const PROJECTS: &str = r#"
[object_types.project]
[object_types.ticket]
[object_types.person]

[link_types.belongs_to]
from = ["ticket"]
to = ["project"]
card = "1"
inverse_card = "0..2"

[link_types.watched_by]
from = ["ticket"]
to = ["person"]
card = "0..1"

[link_types.assigned_to]
from = ["ticket"]
to = ["person"]
cardinality = "one"
card = "0..1"

[link_types.peer]
from = ["person"]
to = ["person"]
symmetric = true
card = "0..2"
"#;

fn new(kind: &str, key: &str) -> Mutation {
    upsert(EntityInput::new(kind, key, key))
}

#[test]
fn a_card_maximum_refuses_the_extra_link_where_cardinality_one_replaces() {
    let o = world(PROJECTS);
    let ticket = upsert(EntityInput::new("ticket", "t", "T").link("belongs_to", "project:p"));
    o.apply(&ctx(), vec![new("project", "p"), new("person", "ada"), new("person", "bo"), ticket]).unwrap();
    o.link(&ctx(), "ticket:t", "watched_by", "person:ada").unwrap();
    let e = o.link(&ctx(), "ticket:t", "watched_by", "person:bo").unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: ticket:t would have 2 watched_by links; card 0..1 allows at most 1 [check: card_max]"
    );
    // cardinality = "one" keeps replacing the old link.
    o.link(&ctx(), "ticket:t", "assigned_to", "person:ada").unwrap();
    o.link(&ctx(), "ticket:t", "assigned_to", "person:bo").unwrap();
    let assignees = o.neighbors(&admin(), "ticket:t", Some("assigned_to")).unwrap();
    assert_eq!(assignees.iter().map(|(_, e)| e.id.as_str()).collect::<Vec<_>>(), vec!["person:bo"]);
}

#[test]
fn a_card_minimum_is_met_by_links_written_with_the_object() {
    let o = world(PROJECTS);
    o.apply(&ctx(), vec![new("project", "p"), new("project", "q")]).unwrap();
    let e = o.upsert(&ctx(), EntityInput::new("ticket", "t", "T")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: ticket:t would have 0 belongs_to links; card 1 needs at least 1 [check: card_min]"
    );
    // The object arrives with its link in one upsert...
    o.upsert(&ctx(), EntityInput::new("ticket", "t", "T").link("belongs_to", "project:p")).unwrap();
    // ...or in the same apply.
    o.apply(&ctx(), vec![new("ticket", "u"), Mutation::Link(LinkInput::new("ticket:u", "belongs_to", "project:q"))])
        .unwrap();
    // A second link is above the maximum, removing the only one below the minimum...
    assert_eq!(check_of(o.link(&ctx(), "ticket:t", "belongs_to", "project:q")), "card_max");
    assert_eq!(check_of(o.unlink(&ctx(), "ticket:t", "belongs_to", "project:p")), "card_min");
    // ...and moving it in one write is neither.
    let unlink = Mutation::Unlink(LinkInput::new("ticket:t", "belongs_to", "project:p"));
    o.apply(&ctx(), vec![unlink, Mutation::Link(LinkInput::new("ticket:t", "belongs_to", "project:q"))]).unwrap();
    // A delete that takes away a link an object needs is refused; deleting
    // the object that needs it is not.
    let e = o.delete(&ctx(), "project:q").unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: ticket:t would have 0 belongs_to links; card 1 needs at least 1 [check: card_min]"
    );
    o.apply(&ctx(), vec![Mutation::Delete(onto_core::EntityRef { id: "ticket:t".into() })]).unwrap();
    o.apply(&ctx(), vec![Mutation::Delete(onto_core::EntityRef { id: "ticket:u".into() })]).unwrap();
    o.delete(&ctx(), "project:q").unwrap();
}

#[test]
fn inverse_card_bounds_the_links_that_end_at_an_object() {
    let o = world(PROJECTS);
    o.upsert(&ctx(), EntityInput::new("project", "p", "P")).unwrap();
    for key in ["t1", "t2"] {
        o.upsert(&ctx(), EntityInput::new("ticket", key, key).link("belongs_to", "project:p")).unwrap();
    }
    let e = o.upsert(&ctx(), EntityInput::new("ticket", "t3", "t3").link("belongs_to", "project:p")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: project:p would be the target of 3 belongs_to links; inverse_card 0..2 allows at most 2 \
         [check: card_max]"
    );
}

#[test]
fn a_symmetric_card_counts_links_at_either_end() {
    let o = world(PROJECTS);
    o.apply(&ctx(), ["a", "b", "c", "z"].map(|k| new("person", k)).to_vec()).unwrap();
    // A symmetric link is stored with the smaller id first: z ends both.
    o.link(&ctx(), "person:z", "peer", "person:a").unwrap();
    o.link(&ctx(), "person:b", "peer", "person:z").unwrap();
    let e = o.link(&ctx(), "person:c", "peer", "person:z").unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: person:z would take part in 3 peer links; card 0..2 allows at most 2 [check: card_max]"
    );
    o.link(&ctx(), "person:a", "peer", "person:c").unwrap();
    assert_eq!(check_of(o.link(&ctx(), "person:a", "peer", "person:b")), "card_max");
}

#[test]
fn an_acknowledged_violator_can_be_repaired_step_by_step() {
    let objects = vec![
        stored("project", "p1", json!({})),
        stored("project", "p2", json!({})),
        stored("project", "p3", json!({})),
        stored("ticket", "over", json!({})),
        stored("ticket", "orphan", json!({})),
    ];
    let links = ["p1", "p2", "p3"]
        .iter()
        .map(|p| stored_link("ticket:over", "belongs_to", &format!("project:{p}"), json!({})))
        .collect();
    let o = legacy_world(PROJECTS, objects, links);
    // Writes that leave their links alone are not judged by the bounds (D3).
    o.upsert(&ctx(), EntityInput::new("ticket", "over", "Over")).unwrap();
    o.upsert(&ctx(), EntityInput::new("ticket", "orphan", "Orphan")).unwrap();
    // A delete that removes one of three links moves toward the maximum...
    o.delete(&ctx(), "project:p3").unwrap();
    // ...adding one moves away from it...
    o.upsert(&ctx(), EntityInput::new("project", "p3", "P3")).unwrap();
    assert_eq!(check_of(o.link(&ctx(), "ticket:over", "belongs_to", "project:p3")), "card_max");
    // ...and an unlink repairs it.
    o.unlink(&ctx(), "ticket:over", "belongs_to", "project:p2").unwrap();
    // Below the minimum, a link is a repair.
    o.link(&ctx(), "ticket:orphan", "belongs_to", "project:p2").unwrap();
}

/// Deletes `id`.
fn delete(id: &str) -> Mutation {
    Mutation::Delete(onto_core::EntityRef { id: id.into() })
}

#[test]
fn an_object_deleted_and_written_again_in_one_commit_is_judged_as_created() {
    // Value rules: every later write is judged against the new object, not
    // the deleted one, so a legacy value cannot come back.
    let mut ranged = replica_schema();
    ranged.extend_toml("[object_types.service]\nproperties.replicas = { type = 'int', min = 1 }\n").unwrap();
    let store = Arc::new(Seeded(MemoryStore::default(), vec![stored_service("a", Some(-5))], Vec::new()));
    let o = Ontology::open(ranged, store, OntologyOptions::default()).unwrap();
    let replicas = |n: i64| upsert(EntityInput::new("service", "a", "a").prop("replicas", n));
    assert_eq!(check_of(o.apply(&ctx(), vec![delete("service:a"), replicas(-5)])), "bad_value");
    assert_eq!(check_of(o.apply(&ctx(), vec![delete("service:a"), replicas(3), replicas(-5)])), "bad_value");
    assert_eq!(prop_of(&o, "service:a", "replicas"), Some(json!(-5)), "the commits are refused whole");

    // required: the new object may not lose what its create gave it, though
    // the deleted one lacked it.
    let accounts = vec![
        stored("account", "legacy", json!({ "email": "old@x.test" })),
        stored("account", "x1", json!({ "email": "dup@x.test", "handle": "x1" })),
        stored("account", "x2", json!({ "email": "dup@x.test", "handle": "x2" })),
    ];
    let o = legacy_world(ACCOUNTS, accounts, Vec::new());
    let unset = Mutation::Patch(EntityPatch {
        id: "account:legacy".into(),
        unset: vec!["handle".into()],
        ..Default::default()
    });
    let reborn = vec![delete("account:legacy"), upsert(account("legacy", "old@x.test")), unset];
    assert_eq!(check_of(o.apply(&ctx(), reborn)), "required_removed");
    // unique: a duplicate stored before the tuple cannot be created again.
    let e = o.apply(&ctx(), vec![delete("account:x1"), upsert(account("x1", "dup@x.test"))]).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: account:x1 and account:x2 share unique (email) of account [check: unique_conflict]"
    );
    o.apply(&ctx(), vec![delete("account:x1"), upsert(account("x1", "x1@x.test"))]).unwrap();

    // card: the new object is held to the plain bounds, whatever the deleted
    // one had.
    let objects = vec![
        stored("project", "p1", json!({})),
        stored("project", "p2", json!({})),
        stored("ticket", "over", json!({})),
        stored("ticket", "orphan", json!({})),
    ];
    let links = ["p1", "p2"]
        .iter()
        .map(|p| stored_link("ticket:over", "belongs_to", &format!("project:{p}"), json!({})))
        .collect();
    let o = legacy_world(PROJECTS, objects, links);
    let ticket = |key: &str, projects: &[&str]| {
        let input = EntityInput::new("ticket", key, key);
        upsert(projects.iter().fold(input, |i, p| i.link("belongs_to", format!("project:{p}"))))
    };
    let e = o.apply(&ctx(), vec![delete("ticket:orphan"), ticket("orphan", &[])]).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: ticket:orphan would have 0 belongs_to links; card 1 needs at least 1 [check: card_min]"
    );
    let e = o.apply(&ctx(), vec![delete("ticket:over"), ticket("over", &["p1", "p2"])]).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: ticket:over would have 2 belongs_to links; card 1 allows at most 1 [check: card_max]"
    );
    o.apply(&ctx(), vec![delete("ticket:orphan"), ticket("orphan", &["p1"])]).unwrap();
    o.apply(&ctx(), vec![delete("ticket:over"), ticket("over", &["p2"])]).unwrap();
}

#[test]
fn card_refusals_neither_name_nor_count_the_links_of_objects_the_writer_may_not_read() {
    let o = world(PROJECTS);
    o.upsert(&ctx(), EntityInput::new("project", "p", "P")).unwrap();
    let secret = EntityInput::new("ticket", "secret", "Secret")
        .prop("visibility", "restricted")
        .prop("acl", json!(["person:boss"]))
        .link("belongs_to", "project:p");
    o.upsert(&ctx(), secret).unwrap();
    // Deleting the project takes the only belongs_to link from a ticket the
    // member may not read: the refusal says neither which nor how many.
    let eve = ActionContext::new(Principal::member("eve", "default"), "default");
    let e = o.delete(&eve, "project:p").unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: another object you cannot read would have too few belongs_to links; card 1 needs at least 1 \
         [check: card_min]"
    );
    // An admin may read it, and is told which and how many.
    let e = o.delete(&ctx(), "project:p").unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: ticket:secret would have 0 belongs_to links; card 1 needs at least 1 [check: card_min]"
    );
    assert!(o.get(&admin(), "project:p").is_ok(), "nothing was deleted");
}

#[test]
fn card_refusals_omit_the_count_when_a_counted_link_ends_at_an_object_the_writer_may_not_read() {
    let o = world(PROJECTS);
    o.upsert(&ctx(), EntityInput::new("project", "p", "P")).unwrap();
    let secret = EntityInput::new("ticket", "secret", "Secret")
        .prop("visibility", "restricted")
        .prop("acl", json!(["person:boss"]))
        .link("belongs_to", "project:p");
    o.upsert(&ctx(), secret).unwrap();
    o.upsert(&ctx(), EntityInput::new("ticket", "t1", "T1").link("belongs_to", "project:p")).unwrap();
    // The project may be read, so it is named; one of the links it would be
    // the target of starts at a ticket the member may not read, so the count
    // is left out.
    let eve = ActionContext::new(Principal::member("eve", "default"), "default");
    let e = o.upsert(&eve, EntityInput::new("ticket", "t2", "T2").link("belongs_to", "project:p")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: project:p would be the target of too many belongs_to links; inverse_card 0..2 allows at most 2 \
         [check: card_max]"
    );
    // An admin may read every counted link's ends, and is told how many.
    let e = o.upsert(&ctx(), EntityInput::new("ticket", "t2", "T2").link("belongs_to", "project:p")).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: project:p would be the target of 3 belongs_to links; inverse_card 0..2 allows at most 2 \
         [check: card_max]"
    );
    // With no counted link ending at a hidden object, the count is given.
    let e = o.unlink(&eve, "ticket:t1", "belongs_to", "project:p").unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid: ticket:t1 would have 0 belongs_to links; card 1 needs at least 1 [check: card_min]"
    );
}

#[test]
fn dry_runs_report_the_commit_end_refusals() {
    let o = world(ACCOUNTS);
    let columns = [("email", "email"), ("handle", "handle")];
    let mapping = SheetMapping {
        kind: "account".into(),
        key: Some("id".into()),
        properties: columns.iter().map(|(c, p)| (c.to_string(), p.to_string())).collect::<BTreeMap<_, _>>(),
        ..Default::default()
    };
    let csv = "id,handle,email\na,a,same@x.test\nb,b,same@x.test\n";
    let dry = o.ingest_sheet(&ctx(), csv, &mapping, true).unwrap_err();
    assert_eq!(dry.check(), Some("unique_conflict"), "{dry}");
    let real = o.ingest_sheet(&ctx(), csv, &mapping, false).unwrap_err();
    assert_eq!(real.to_string(), dry.to_string());
    assert!(o.get(&admin(), "account:a").is_err(), "nothing was written");
}

/// Tickets that are closed, unique by number and need an owner, links
/// with a required role and at most one project, and an action that gives
/// a ticket an owner.
const REPLAYED: &str = r#"
[object_types.project]

[object_types.ticket]
closed = true
unique = [["number"]]
properties.number = { type = "int" }
properties.owner = { type = "string", required = true }

[link_types.belongs_to]
from = ["ticket"]
to = ["project"]
closed = true
card = "0..1"
properties.role = { type = "enum", values = ["main"], required = true }

[action_types.claim]
description = "Give a ticket an owner."
risk = "low"
parameters.ticket = { type = "entity", kinds = ["ticket"], required = true }

[[action_types.claim.effects]]
patch = { id = "{ticket}", props = { owner = "ada" } }
"#;

/// Two tickets that break the new rules of [`REPLAYED`] between them (the
/// same number, an undeclared property, a legacy link without its role),
/// plus `more`.
fn replayed_world(more: Vec<Entity>) -> Ontology {
    let mut objects = vec![
        stored("project", "p1", json!({})),
        stored("project", "p2", json!({})),
        stored("ticket", "keep", json!({ "number": 1, "owner": "kim" })),
        stored("ticket", "dup", json!({ "number": 1, "owner": "dan", "color": "red" })),
    ];
    objects.extend(more);
    let links = vec![
        stored_link("ticket:keep", "belongs_to", "project:p1", json!({ "role": "main" })),
        stored_link("ticket:dup", "belongs_to", "project:p2", json!({})),
    ];
    legacy_world(REPLAYED, objects, links)
}

#[test]
fn merges_are_not_judged_by_the_new_rules() {
    let o = replayed_world(Vec::new());
    // A write would be refused: the moved link lacks its role (and breaks card)...
    let moved = vec![link_with("ticket:keep", "belongs_to", "project:p2", json!({}))];
    assert_eq!(check_of(o.apply(&ctx(), moved)), "required_missing");
    // ...but a merge moves stored data (D6).
    o.merge(&ctx(), "ticket:keep", "ticket:dup").unwrap();
    assert_eq!(prop_of(&o, "ticket:keep", "color"), Some(json!("red")));
    let projects = o.neighbors(&admin(), "ticket:keep", Some("belongs_to")).unwrap();
    assert_eq!(projects.len(), 2);
    let merged =
        o.events(&admin(), &EventFilter { action: Some("entity.merge".into()), ..Default::default() }).unwrap();
    assert_eq!(merged[0].intent.as_deref(), Some("entity.merge"));
}

#[test]
fn undo_is_not_judged_by_the_new_rules() {
    // A ticket stored before `owner` was required.
    let o = replayed_world(vec![stored("ticket", "lone", json!({ "number": 2 }))]);
    let params = json!({ "ticket": "ticket:lone" }).as_object().cloned().unwrap();
    let r = o.apply_action(&ctx(), "claim", &params, ApplyOptions::default()).unwrap();
    let owner = prop_of(&o, "ticket:lone", "owner");
    assert_eq!((r.status.as_str(), owner), ("applied", Some(json!("ada"))), "{:?}", r.reason);
    // The inverse unsets the owner the action added: a write would be refused...
    let unset = EntityPatch { id: "ticket:lone".into(), unset: vec!["owner".into()], ..Default::default() };
    assert_eq!(check_of(o.patch(&ctx(), unset)), "required_removed");
    // ...an undo restores what was stored (D6).
    o.undo_action(&ctx(), &r.id, false).unwrap();
    assert_eq!(prop_of(&o, "ticket:lone", "owner"), None);
    let undone = o.events(&admin(), &EventFilter { action: Some("action.undo".into()), ..Default::default() }).unwrap();
    assert_eq!(undone[0].intent.as_deref(), Some("action.undo"));
}

const DERIVED: &str = r#"
[object_types.note]

[link_types.derived_from]
provenance = true
properties.why = { type = "string", required = true }

[action_types.drop]
parameters.note = { type = "entity", kinds = ["note"], required = true }

[[action_types.drop.effects]]
delete = "{note}"
"#;

/// The `derived_from` links `o` holds, with their properties.
fn derived_links(o: &Ontology) -> Vec<(String, String, Map<String, Value>)> {
    o.read(|g, _| {
        let links = g.links().filter(|l| l.rel == "derived_from");
        links.map(|l| (l.from.clone(), l.to.clone(), l.props.clone())).collect()
    })
}

#[test]
fn an_undo_restores_only_the_provenance_edges_that_were_stored() {
    let note = |key: &str, from: Option<&str>| Entity {
        provenance: from.map(|f| Provenance { derived_from: vec![f.into()], ..Default::default() }),
        ..stored("note", key, json!({}))
    };
    let drop_a = |o: &Ontology| {
        let params = json!({ "note": "note:a" }).as_object().cloned().unwrap();
        let confirmed = ApplyOptions { confirm: true, ..Default::default() };
        let r = o.apply_action(&ctx(), "drop", &params, confirmed).unwrap();
        assert_eq!(r.status, "applied", "{:?}", r.reason);
        o.undo_action(&ctx(), &r.id, false).unwrap();
    };
    // A write that names provenance gets no edge when the link type
    // requires a property, and the undo of a delete invents none.
    let o = Ontology::in_memory(Schema::from_toml(DERIVED).unwrap());
    o.upsert(&ctx(), EntityInput::new("note", "src", "Source")).unwrap();
    let provenance = Provenance { derived_from: vec!["note:src".into()], ..Default::default() };
    o.upsert(&ctx(), EntityInput { provenance: Some(provenance), ..EntityInput::new("note", "a", "A") }).unwrap();
    assert!(derived_links(&o).is_empty());
    drop_a(&o);
    assert!(o.get(&admin(), "note:a").is_ok(), "the undo restored the note");
    assert!(derived_links(&o).is_empty(), "the undo wrote an edge that was never stored");
    // A legacy edge stored without its property comes back as it was (D6).
    let legacy = stored_link("note:a", "derived_from", "note:src", json!({}));
    let o = legacy_world(DERIVED, vec![note("src", None), note("a", Some("note:src"))], vec![legacy]);
    assert_eq!(derived_links(&o).len(), 1);
    drop_a(&o);
    assert!(o.get(&admin(), "note:a").is_ok(), "the undo restored the note");
    assert_eq!(derived_links(&o), vec![("note:a".into(), "note:src".into(), Map::new())]);
}

#[test]
fn schema_migrations_are_not_judged_by_the_new_rules() {
    let o = replayed_world(Vec::new());
    // The mover re-creates both tickets and their links under the new kind.
    let rename = set(json!({ "changes": [ { "op": "rename_object_type", "from": "ticket", "to": "issue" } ] }));
    let plan = o.schema_plan(&admin(), &rename).unwrap();
    assert!(plan.applicable(), "{plan:?}");
    o.schema_apply(&ctx(), rename).unwrap();
    assert_eq!(prop_of(&o, "issue:keep", "number"), prop_of(&o, "issue:dup", "number"));
    assert_eq!(prop_of(&o, "issue:dup", "color"), Some(json!("red")));
    assert_eq!(o.neighbors(&admin(), "issue:dup", Some("belongs_to")).unwrap().len(), 1);
    // Writes after it are judged again.
    let changed = EntityInput::new("issue", "dup", "dup").prop("color", "blue");
    assert_eq!(check_of(o.upsert(&ctx(), changed)), "undeclared_property");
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

    #[test]
    fn the_write_judge_holds_across_processes() {
        let Some(pg) = TestTenant::new("typed_judge") else { return };
        let schema = Schema::from_toml(&format!("{ACCOUNTS}{PROJECTS}")).unwrap();
        let o = pg.open(schema.clone(), OntologyOptions::default());
        o.upsert(&ctx(), account("ada", "ada@x.test")).unwrap();
        // Another process judges against what the first one stored...
        let other = pg.open(schema, OntologyOptions::default());
        assert_eq!(check_of(other.upsert(&ctx(), account("bo", "ada@x.test"))), "unique_conflict");
        assert_eq!(check_of(other.upsert(&ctx(), EntityInput::new("ticket", "t", "T"))), "card_min");
        let ticket = upsert(EntityInput::new("ticket", "t", "T").link("belongs_to", "project:p"));
        other.apply(&ctx(), vec![new("project", "p"), ticket]).unwrap();
        other.upsert(&ctx(), account("bo", "bo@x.test")).unwrap();
        // ...and a write that raced it is judged again on the caught-up graph.
        assert_eq!(check_of(o.upsert(&ctx(), account("cy", "bo@x.test"))), "unique_conflict");
        assert_eq!(check_of(o.delete(&ctx(), "project:p")), "card_min");
        let removed = EntityInput::new("account", "ada", "ada").prop("handle", Value::Null);
        assert_eq!(check_of(o.upsert(&ctx(), removed)), "required_removed");
        // Nothing refused was stored.
        let fresh = pg.open(Schema::from_toml(&format!("{ACCOUNTS}{PROJECTS}")).unwrap(), OntologyOptions::default());
        assert!(fresh.get(&admin(), "account:cy").is_err());
        assert_eq!(prop_of(&fresh, "account:ada", "handle"), Some(json!("ada")));
        assert_eq!(fresh.neighbors(&admin(), "ticket:t", Some("belongs_to")).unwrap().len(), 1);
    }
}
