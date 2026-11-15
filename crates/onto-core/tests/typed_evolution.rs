//! The typed ontology, stage 3: schema evolution (docs/design/TYPED.md
//! section 7.1). The planner finds stored data that a new or newly inherited
//! enforced declaration breaks (a unique tuple, `closed`, link properties,
//! link-count bounds), resolves it with a migration or an `acknowledge`
//! naming its check, names what a change removes or loosens, and keeps unique
//! tuples in step with property renames and deletes.

mod common;

use serde_json::{Map, Value, json};

use onto_core::action_types::Risk;
use onto_core::live_schema::SchemaPlan;
use onto_core::proposals::{NS_PROPOSALS, ProposalInput};
use onto_core::{
    ActionContext, Decision, EntityInput, EntityPatch, EventFilter, LinkInput, Mutation, Ontology, Principal, Schema,
    SchemaChangeSet,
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

fn world(toml: &str) -> Ontology {
    Ontology::in_memory(Schema::from_toml(toml).expect("schema"))
}

fn object(props: Value) -> Map<String, Value> {
    props.as_object().cloned().unwrap_or_default()
}

/// The stored definition of object type `name`, edited by `edit`, as a
/// `put_object_type` change carrying `migrations`.
fn put_type(o: &Ontology, name: &str, edit: Value, migrations: Value) -> Value {
    let mut def = serde_json::to_value(&o.schema().object_types[name]).unwrap();
    for (k, v) in object(edit) {
        def[k] = v;
    }
    json!({ "op": "put_object_type", "name": name, "def": def, "migrations": migrations })
}

/// The stored definition of link type `name`, edited by `edit`, as a
/// `put_link_type` change carrying `migrations`.
fn put_link(o: &Ontology, name: &str, edit: Value, migrations: Value) -> Value {
    let mut def = serde_json::to_value(&o.schema().link_types[name]).unwrap();
    for (k, v) in object(edit) {
        if v.is_null() {
            def.as_object_mut().unwrap().remove(&k);
        } else {
            def[k] = v;
        }
    }
    json!({ "op": "put_link_type", "name": name, "def": def, "migrations": migrations })
}

/// A plan of one change.
fn plan_of(o: &Ontology, change: Value) -> SchemaPlan {
    o.schema_plan(&admin(), &set(json!({ "changes": [change] }))).unwrap()
}

fn person(key: &str, email: &str) -> EntityInput {
    EntityInput::new("person", key, key).prop("email", email)
}

fn link_with(from: &str, rel: &str, to: &str, props: Value) -> Mutation {
    Mutation::Link(LinkInput { from: from.into(), rel: rel.into(), to: to.into(), props: object(props) })
}

/// The migrations that leave an issue of `check` unresolved: none, a bare
/// `acknowledge`, and one that names another check.
fn unresolving(check: &str) -> Vec<Value> {
    let other = if check == "card" { "unique_conflict" } else { "card" };
    vec![
        json!([]),
        json!([{ "action": "acknowledge", "note": "known" }]),
        json!([{ "action": "acknowledge", "check": other }]),
    ]
}

/// The plan of `change(migrations)` needs a migration for every set of
/// [`unresolving`] migrations, and is applicable with `acknowledge { check }`
/// (which it records as a warning containing `kept`).
fn only_its_check_acknowledges(o: &Ontology, check: &str, kept: &str, change: impl Fn(Value) -> Value) {
    for migrations in unresolving(check) {
        let p = plan_of(o, change(migrations.clone()));
        assert!(p.valid && !p.applicable(), "{migrations} must not resolve {check}: {p:?}");
        assert!(p.needs_migration.iter().any(|n| n.contains(check)), "{:?}", p.needs_migration);
    }
    let p = plan_of(o, change(json!([{ "action": "acknowledge", "check": check }])));
    assert!(p.applicable(), "{p:?}");
    assert!(p.breaking, "an acknowledged issue is still a break");
    assert!(p.warnings.iter().any(|w| w.contains(kept)), "{:?}", p.warnings);
}

// ── unique tuples ────────────────────────────────────────────────────────

const PEOPLE: &str = r#"
[object_types.person]
properties.email = { type = "string" }
properties.team = { type = "string" }
"#;

fn people_with_a_shared_email() -> Ontology {
    let o = world(PEOPLE);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(person("a", "x@test")),
            Mutation::Upsert(person("b", "x@test")),
            Mutation::Upsert(person("c", "y@test")),
        ],
    )
    .unwrap();
    // The same email in another workspace shares nothing.
    o.upsert(&ActionContext::new(admin(), "other"), person("d", "x@test")).unwrap();
    o
}

#[test]
fn a_new_unique_tuple_over_shared_values_needs_a_migration() {
    let o = people_with_a_shared_email();
    let unique = |migrations: Value| put_type(&o, "person", json!({ "unique": [["email"]] }), migrations);
    let p = plan_of(&o, unique(json!([])));
    let reason = "2 entities share unique (email) of person in their workspace (1 group)";
    assert_eq!(
        p.needs_migration,
        [format!("{reason}: fix the data first, or add acknowledge with check unique_conflict")]
    );
    assert!(p.changes[0].breaking && p.changes[0].reasons.contains(&reason.to_string()), "{:?}", p.changes);
    assert_eq!(p.issue_samples.len(), 1);
    let sample = &p.issue_samples[0];
    assert_eq!((sample.check.as_str(), sample.change), ("unique_conflict", Some(0)));
    assert_eq!(sample.sample, ["person:a", "person:b"]);
    only_its_check_acknowledges(&o, "unique_conflict", "2 entities keep sharing unique (email) of person", unique);
    // An acknowledgement for the whole set accepts it too.
    let whole = set(json!({ "changes": [unique(json!([]))],
        "migrations": [{ "action": "acknowledge", "check": "unique_conflict" }] }));
    assert!(o.schema_plan(&admin(), &whole).unwrap().applicable());
    // Data fixed first needs nothing.
    let fixed =
        EntityPatch { id: "person:b".into(), props: object(json!({ "email": "z@test" })), ..Default::default() };
    o.patch(&ctx(), fixed).unwrap();
    let p = plan_of(&o, unique(json!([])));
    assert!(p.applicable() && !p.breaking, "{p:?}");
}

#[test]
fn issue_samples_name_only_what_the_planner_may_read_and_stay_out_of_proposals() {
    let o = people_with_a_shared_email();
    let hidden = person("boss", "x@test").prop("visibility", "restricted").prop("acl", json!(["person:boss"]));
    o.upsert(&ctx(), hidden).unwrap();
    let unique = set(json!({ "changes": [put_type(&o, "person", json!({ "unique": [["email"]] }), json!([]))] }));
    let eve = Principal::member("eve", "default");
    let p = o.schema_plan(&eve, &unique).unwrap();
    assert!(p.issue_samples[0].reason.starts_with("3 entities share"), "{:?}", p.issue_samples);
    assert_eq!(p.issue_samples[0].sample, ["person:a", "person:b"], "the count covers what eve may not read");
    assert!(o.schema_plan(&admin(), &unique).unwrap().issue_samples[0].sample.contains(&"person:boss".to_string()));
    let input =
        ProposalInput { title: "Unique emails".into(), rationale: String::new(), change_set: unique, source: None };
    let id = o.propose_schema(&ctx(), input).unwrap().proposal.id;
    let stored = o.store().kv_get(NS_PROPOSALS, &id).unwrap().expect("the stored proposal");
    assert!(stored["plan"].get("issue_samples").is_none(), "a stored plan names no objects: {}", stored["plan"]);
    assert!(stored["plan"]["needs_migration"].as_array().is_some_and(|n| !n.is_empty()), "it keeps the counts");
    // Each reader of the proposal sees the samples they may read.
    let seen = |p: &Principal| o.get_proposal(p, &id).unwrap().proposal.plan.issue_samples[0].sample.clone();
    assert_eq!(seen(&eve), ["person:a", "person:b"]);
    assert!(seen(&admin()).contains(&"person:boss".to_string()));
}

const MEMOS: &str = r#"
[object_types.memo]
properties.code = { type = "string" }

[object_types.note]
properties.code = { type = "string" }
"#;

/// A `kind:secret` object only `person:boss` (and admins) may read.
fn secret(kind: &str) -> EntityInput {
    EntityInput::new(kind, "secret", "Secret")
        .prop("code", "TOPSECRET-42")
        .prop("visibility", "restricted")
        .prop("acl", json!(["person:boss"]))
}

#[test]
fn a_migration_error_quotes_stored_values_only_to_whoever_may_read_the_objects_it_writes() {
    use onto_core::policy::Role;
    let steward = Role::parse("schema_steward").unwrap();
    let governance = onto_core::live_schema::Governance { approve_roles: vec![steward.clone()], ..Default::default() };
    let o = Ontology::open(
        Schema::from_toml(MEMOS).unwrap(),
        std::sync::Arc::new(onto_core::store::MemoryStore::default()),
        onto_core::OntologyOptions { governance, ..Default::default() },
    )
    .unwrap();
    let eve = Principal::viewer("eve", "*");
    let approver = Principal::new("sam", vec![Role::Viewer, steward], vec!["*".into()]);
    let to_int = set(json!({ "changes": [
        { "op": "delete_object_type", "name": "note" },
        { "op": "rename_object_type", "from": "memo", "to": "note" },
        { "op": "put_property", "object_type": "note", "name": "code", "def": { "type": "int" } } ] }));
    // Filed while no memo exists, so it validates.
    let input = |set: &SchemaChangeSet| ProposalInput {
        title: "Numeric codes".into(),
        rationale: String::new(),
        change_set: set.clone(),
        source: None,
    };
    let id = o.propose_schema(&ctx(), input(&to_int)).unwrap().proposal.id;
    o.upsert(&ctx(), secret("memo")).unwrap();
    assert!(o.get(&eve, "memo:secret").is_err(), "eve may not read the memo");
    let quoted = "TOPSECRET-42";
    // The planner, the proposer and the approver who may not read the memo
    // learn that the migration fails, not what it holds.
    let neutral = "migration does not validate (its error names objects you may not read)";
    let p = o.schema_plan(&eve, &to_int).unwrap();
    assert_eq!(p.errors, [neutral]);
    let e = o.propose_schema(&ActionContext::new(eve.clone(), "default"), input(&to_int)).unwrap_err();
    assert!(e.to_string().contains(neutral) && !e.to_string().contains(quoted), "{e}");
    // Once the schema moves on, a reader of the open proposal gets a fresh
    // preview, planned as that reader may see the graph.
    let other = json!({ "op": "put_object_type", "name": "other", "def": {} });
    o.schema_apply(&ctx(), set(json!({ "changes": [other] }))).unwrap();
    let seen = o.get_proposal(&eve, &id).unwrap();
    assert!(seen.stale, "{seen:?}");
    assert_eq!(seen.preview.as_ref().map(|p| p.errors.clone()), Some(vec![neutral.to_string()]));
    let view = serde_json::to_string(&seen).unwrap();
    assert!(!view.contains(quoted), "{view}");
    let e = o.review_proposal(&ActionContext::new(approver, "default"), &id, Decision::Approve, "", None).unwrap_err();
    assert!(e.to_string().contains(neutral) && !e.to_string().contains(quoted), "{e}");
    // An admin may read the memo and sees the value that fails.
    let p = o.schema_plan(&admin(), &to_int).unwrap();
    assert!(p.errors.iter().any(|e| e.contains(quoted)), "{:?}", p.errors);

    // A retype onto an id that exists names both ids only to a planner who
    // may read both.
    let o = world(MEMOS);
    o.upsert(&ctx(), secret("memo")).unwrap();
    o.upsert(&ctx(), secret("note")).unwrap();
    let retype = set(json!({ "changes": [{ "op": "delete_object_type", "name": "memo",
        "migrations": [{ "action": "retype", "to": "note" }] }] }));
    let p = o.schema_plan(&eve, &retype).unwrap();
    assert_eq!(p.errors, ["cannot retype an object: its new id already exists"]);
    let p = o.schema_plan(&admin(), &retype).unwrap();
    assert_eq!(p.errors, ["cannot retype memo:secret: note:secret already exists"]);
}

/// How long a plan takes that retypes one guest into a person scope where
/// `n` people already share an empty email under an acknowledged tuple.
fn plan_time_with_a_shared_group(n: usize) -> std::time::Duration {
    let o = world(&format!("{PEOPLE}\n[object_types.guest]\nproperties.email = {{ type = \"string\" }}\n"));
    let mut people: Vec<Mutation> = (0..n).map(|i| Mutation::Upsert(person(&format!("p{i}"), ""))).collect();
    people.push(Mutation::Upsert(EntityInput::new("guest", "g", "G").prop("email", "")));
    o.apply(&ctx(), people).unwrap();
    let ack = json!([{ "action": "acknowledge", "check": "unique_conflict" }]);
    o.schema_apply(&ctx(), set(json!({ "changes": [put_type(&o, "person", json!({ "unique": [["email"]] }), ack)] })))
        .unwrap();
    let retype = set(json!({ "changes": [{ "op": "delete_object_type", "name": "guest",
        "migrations": [{ "action": "retype", "to": "person" }] }] }));
    let start = std::time::Instant::now();
    let p = o.schema_plan(&admin(), &retype).unwrap();
    let took = start.elapsed();
    assert_eq!(p.issue_samples[0].sample, ["guest:g"], "only the moved object shares the tuple anew");
    assert!(p.issue_samples[0].reason.ends_with(&format!("; {n} more accepted before)")), "{:?}", p.issue_samples);
    took
}

#[test]
fn a_large_group_accepted_before_costs_the_planner_linear_time() {
    // The fastest of a few runs at each size. Eight times the objects take
    // about eight times as long; a pass over the group per member of it
    // (as when it searched a list of the accepted ones) takes some twenty.
    let best = |n: usize, runs: usize| (0..runs).map(|_| plan_time_with_a_shared_group(n)).min().unwrap_or_default();
    let (small, large) = (best(2_000, 3), best(16_000, 2));
    let growth = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(growth < 14.0, "8x the objects took {growth:.1}x the time ({small:?} to {large:?})");
}

#[test]
fn an_acknowledged_tuple_binds_new_writes_and_keeps_the_old_pair() {
    let o = people_with_a_shared_email();
    let unique = put_type(
        &o,
        "person",
        json!({ "unique": [["email"]] }),
        json!([{ "action": "acknowledge", "check": "unique_conflict" }]),
    );
    o.schema_apply(&ctx(), set(json!({ "changes": [unique] }))).unwrap();
    // A write that leaves the tuple alone is not judged by it (D3).
    o.upsert(&ctx(), person("a", "x@test").prop("team", "core")).unwrap();
    // A new object sharing it is refused...
    let e = o.upsert(&ctx(), person("e", "x@test")).unwrap_err();
    assert_eq!(e.check(), Some("unique_conflict"), "{e}");
    // ...while the acknowledged pair stays.
    for id in ["person:a", "person:b"] {
        assert_eq!(o.get(&admin(), id).unwrap().props["email"], json!("x@test"));
    }
}

const ACCOUNTS: &str = r#"
[object_types.account]
unique = [["email"]]
properties.email = { type = "string" }

[object_types.admin_account]
properties.email = { type = "string" }
properties.handle = { type = "string" }
"#;

#[test]
fn a_type_that_starts_to_extend_a_unique_parent_joins_its_tuple() {
    let o = world(ACCOUNTS);
    o.upsert(&ctx(), EntityInput::new("account", "ada", "Ada").prop("email", "ada@test")).unwrap();
    o.upsert(&ctx(), EntityInput::new("admin_account", "root", "Root").prop("email", "ada@test")).unwrap();
    let extend = |migrations: Value| put_type(&o, "admin_account", json!({ "extends": "account" }), migrations);
    let p = plan_of(&o, extend(json!([])));
    assert_eq!(
        p.needs_migration,
        ["2 entities share unique (email) of account in their workspace (1 group): fix the data first, or add \
          acknowledge with check unique_conflict"]
    );
    assert_eq!(p.issue_samples[0].change, Some(0), "attributed to the change that widens the scope");
    only_its_check_acknowledges(&o, "unique_conflict", "keep sharing unique (email) of account", extend);
}

// ── closed ───────────────────────────────────────────────────────────────

const VENDORS: &str = r#"
[object_types.vendor]
description = "Supplier."
properties.name = { type = "string" }

[object_types.asset]
closed = true
properties.tag = { type = "string" }

[object_types.laptop]
properties.tag = { type = "string" }
properties.ram = { type = "int" }
"#;

fn vendors() -> Ontology {
    let o = world(VENDORS);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(
                EntityInput::new("vendor", "v1", "V1")
                    .prop("name", "Acme")
                    .prop("color", "red")
                    .prop("visibility", "public"),
            ),
            Mutation::Upsert(EntityInput::new("vendor", "v2", "V2").prop("color", "blue").prop("size", 3)),
            Mutation::Upsert(
                EntityInput::new("laptop", "l1", "L1").prop("tag", "t1").prop("ram", 16).prop("color", "grey"),
            ),
        ],
    )
    .unwrap();
    o
}

#[test]
fn closing_a_type_over_undeclared_values_needs_a_migration() {
    let o = vendors();
    let close = |migrations: Value| put_type(&o, "vendor", json!({ "closed": true }), migrations);
    let p = plan_of(&o, close(json!([])));
    assert_eq!(
        p.needs_migration,
        [
            "2 vendor entities hold color, which closed vendor does not declare: add drop_values or acknowledge \
             with check undeclared_property",
            "1 vendor entities hold size, which closed vendor does not declare: add drop_values or acknowledge \
             with check undeclared_property",
        ],
        "one issue per property; visibility is always accepted"
    );
    only_its_check_acknowledges(&o, "undeclared_property", "2 vendor entities keep undeclared color", close);
    // drop_values resolves each property it names.
    let drop_color = close(json!([{ "action": "drop_values", "property": "color" }]));
    assert_eq!(plan_of(&o, drop_color).needs_migration.len(), 1, "size still needs one");
    let drop_both = close(json!([
        { "action": "drop_values", "property": "color" },
        { "action": "drop_values", "property": "size" } ]));
    let p = plan_of(&o, drop_both.clone());
    assert!(p.applicable(), "{p:?}");
    assert_eq!(p.migration.entities_updated, 2);
    o.schema_apply(&ctx(), set(json!({ "changes": [drop_both] }))).unwrap();
    let v1 = o.get(&admin(), "vendor:v1").unwrap();
    assert_eq!((v1.props.get("color"), v1.props.get("visibility")), (None, Some(&json!("public"))));
    assert_eq!(o.get(&admin(), "vendor:v2").unwrap().props.get("size"), None);
}

#[test]
fn an_unchanged_rule_never_triggers_a_detector() {
    let o = vendors();
    let close = put_type(
        &o,
        "vendor",
        json!({ "closed": true }),
        json!([{ "action": "acknowledge", "check": "undeclared_property" }]),
    );
    o.schema_apply(&ctx(), set(json!({ "changes": [close] }))).unwrap();
    // The acknowledged values stay; editing the closed type again is no break.
    let described = put_type(&o, "vendor", json!({ "description": "A supplier we buy from." }), json!([]));
    let p = plan_of(&o, described);
    assert!(p.applicable() && !p.breaking && p.issue_samples.is_empty(), "{p:?}");
    // Nor is a unique tuple whose rule stays as it was.
    let o = people_with_a_shared_email();
    let ack = json!([{ "action": "acknowledge", "check": "unique_conflict" }]);
    o.schema_apply(&ctx(), set(json!({ "changes": [put_type(&o, "person", json!({ "unique": [["email"]] }), ack)] })))
        .unwrap();
    let p = plan_of(&o, put_type(&o, "person", json!({ "description": "Someone." }), json!([])));
    assert!(p.applicable() && !p.breaking, "{p:?}");
}

const REPLICAS: &str = r#"
[object_types.service]
properties.replicas = { type = "int" }
properties.owner = { type = "string" }

[action_types.scale]
risk = "low"
parameters.service = { type = "entity", kinds = ["service"], required = true }

[[action_types.scale.effects]]
patch = { id = "{service}", props = { replicas = 3 } }
"#;

#[test]
fn a_value_an_undo_restores_under_an_unchanged_range_blocks_no_later_change() {
    let o = world(REPLICAS);
    o.upsert(&ctx(), EntityInput::new("service", "a", "A").prop("replicas", -5)).unwrap();
    let params = json!({ "service": "service:a" }).as_object().cloned().unwrap();
    let r = o.apply_action(&ctx(), "scale", &params, Default::default()).unwrap();
    assert_eq!(r.status, "applied", "{:?}", r.reason);
    let min_one = json!({ "op": "put_property", "object_type": "service", "name": "replicas",
        "def": { "type": "int", "min": 1 } });
    o.schema_apply(&ctx(), set(json!({ "changes": [min_one] }))).unwrap();
    // The undo restores the value the action replaced (D6).
    o.undo_action(&ctx(), &r.id, false).unwrap();
    assert_eq!(o.get(&admin(), "service:a").unwrap().props["replicas"], json!(-5));
    let legacy = "1 service entities hold values of replicas that are not int of at least 1; they were stored \
                  before that rule (set_default, convert or drop_values would fix them)";
    for change in [
        json!({ "op": "put_property", "object_type": "service", "name": "region", "def": { "type": "string" } }),
        json!({ "op": "put_property", "object_type": "service", "name": "owner",
            "def": { "type": "string", "description": "Who runs it." } }),
        json!({ "op": "put_property", "object_type": "service", "name": "replicas",
            "def": { "type": "int", "min": 1, "description": "How many run." } }),
        put_type(&o, "service", json!({ "description": "Something we run." }), json!([])),
    ] {
        let p = plan_of(&o, change.clone());
        assert!(p.applicable() && !p.breaking && p.risk != Risk::High, "{change}: {p:?}");
        assert_eq!(p.warnings, [legacy], "{change}");
    }
    // A migration still fixes them when asked to.
    let fixed = json!({ "op": "put_property", "object_type": "service", "name": "region", "def": { "type": "string" },
        "migrations": [{ "action": "drop_values", "property": "replicas" }] });
    o.schema_apply(&ctx(), set(json!({ "changes": [fixed] }))).unwrap();
    assert!(o.get(&admin(), "service:a").unwrap().props.get("replicas").is_none());
    // A rule that changes judges them again.
    let o = world(REPLICAS);
    o.upsert(&ctx(), EntityInput::new("service", "a", "A").prop("replicas", -5)).unwrap();
    let p = plan_of(
        &o,
        json!({ "op": "put_property", "object_type": "service", "name": "replicas",
            "def": { "type": "int", "min": 1 } }),
    );
    assert!(!p.applicable() && p.breaking, "{p:?}");
}

const AGES: &str = r#"
[object_types.party]
properties.age = { type = "int" }

[object_types.person]
extends = "party"
description = "Someone."
"#;

#[test]
fn a_value_issue_goes_with_the_change_that_alters_its_rule_not_an_earlier_description_put() {
    let o = world(AGES);
    o.upsert(&ctx(), EntityInput::new("person", "a", "A").prop("age", -5)).unwrap();
    let described = put_type(&o, "person", json!({ "description": "A human." }), json!([]));
    let ranged = json!({ "op": "put_property", "object_type": "party", "name": "age",
        "def": { "type": "int", "min": 0 }, "migrations": [{ "action": "drop_values", "property": "age" }] });
    let p = o.schema_plan(&admin(), &set(json!({ "changes": [described, ranged] }))).unwrap();
    let reason = "1 person entities hold values of age that are not int of at least 0";
    assert!(!p.changes[0].breaking && p.changes[0].reasons.is_empty(), "{:?}", p.changes);
    assert!(p.changes[1].breaking && p.changes[1].reasons.contains(&reason.to_string()), "{:?}", p.changes);
    assert!(p.risk_reasons.iter().any(|r| r.starts_with("breaking: put_property party.age")), "{:?}", p.risk_reasons);
    // A removed property's acknowledgement goes with the change that deletes it.
    let described = put_type(&o, "person", json!({ "description": "A human." }), json!([]));
    let deleted = json!({ "op": "delete_property", "object_type": "party", "name": "age",
        "migrations": [{ "action": "acknowledge" }] });
    let p = o.schema_plan(&admin(), &set(json!({ "changes": [described, deleted] }))).unwrap();
    assert!(p.applicable(), "{p:?}");
    assert!(p.warnings.iter().any(|w| w.contains("keep untyped values of age (acknowledged)")), "{:?}", p.warnings);
}

#[test]
fn a_type_that_starts_to_extend_a_closed_parent_becomes_closed() {
    let o = vendors();
    let extend = |migrations: Value| put_type(&o, "laptop", json!({ "extends": "asset" }), migrations);
    let p = plan_of(&o, extend(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 laptop entities hold color, which closed laptop does not declare: add drop_values or acknowledge with \
          check undeclared_property"],
        "ram and tag are declared"
    );
    only_its_check_acknowledges(&o, "undeclared_property", "1 laptop entities keep undeclared color", extend);
}

// ── link properties ──────────────────────────────────────────────────────

const OWNERSHIP: &str = r#"
[object_types.person]
[object_types.project]
[object_types.ticket]
[object_types.doc]

[interfaces.reviewable]

[link_types.owns]
from = ["person"]
to = ["project"]

[link_types.belongs_to]
from = ["ticket"]
to = ["project"]

[link_types.reviewed_by]
from = ["reviewable"]
to = ["person"]
card = "1.."
"#;

fn ownership() -> Ontology {
    let o = world(OWNERSHIP);
    let new = |kind: &str, key: &str| Mutation::Upsert(EntityInput::new(kind, key, key));
    o.apply(
        &ctx(),
        vec![
            new("person", "a"),
            new("person", "b"),
            new("project", "p1"),
            new("project", "p2"),
            new("project", "p3"),
            new("ticket", "t1"),
            new("ticket", "t2"),
            new("doc", "d1"),
        ],
    )
    .unwrap();
    o.apply(
        &ctx(),
        vec![
            link_with("person:a", "owns", "project:p1", json!({ "since": "yesterday" })),
            link_with("person:a", "owns", "project:p2", json!({ "since": "2026-01-02" })),
            link_with("person:a", "owns", "project:p3", json!({ "note": "kept" })),
            link_with("person:b", "owns", "project:p1", json!({})),
            link_with("ticket:t1", "belongs_to", "project:p1", json!({})),
        ],
    )
    .unwrap();
    o
}

fn owned_by(o: &Ontology, id: &str) -> usize {
    o.neighbors(&admin(), id, Some("owns")).unwrap().len()
}

#[test]
fn link_properties_that_no_longer_fit_need_a_migration() {
    let o = ownership();
    let typed =
        |migrations: Value| put_link(&o, "owns", json!({ "properties": { "since": { "type": "date" } } }), migrations);
    let p = plan_of(&o, typed(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 owns links hold properties that link type owns does not accept: add delete_links or acknowledge with \
          check link_properties"]
    );
    assert_eq!(p.issue_samples[0].sample, ["person:a -owns-> project:p1"]);
    only_its_check_acknowledges(&o, "link_properties", "1 owns links keep properties that do not fit", typed);
    let deleted = typed(json!([{ "action": "delete_links" }]));
    assert!(plan_of(&o, deleted.clone()).applicable());
    o.schema_apply(&ctx(), set(json!({ "changes": [deleted] }))).unwrap();
    assert_eq!(owned_by(&o, "person:a"), 2, "only the link that does not fit goes");
}

#[test]
fn closing_a_link_type_over_undeclared_link_properties_needs_a_migration() {
    let o = ownership();
    let closed = |migrations: Value| {
        put_link(&o, "owns", json!({ "closed": true, "properties": { "since": { "type": "string" } } }), migrations)
    };
    let p = plan_of(&o, closed(json!([])));
    assert_eq!(p.issue_samples[0].sample, ["person:a -owns-> project:p3"], "note is not declared");
    only_its_check_acknowledges(&o, "link_properties", "1 owns links keep", closed);
}

// ── card and inverse_card ────────────────────────────────────────────────

#[test]
fn a_new_card_maximum_needs_keep_latest_delete_links_or_an_acknowledgement() {
    let o = ownership();
    let bounded = |migrations: Value| put_link(&o, "owns", json!({ "card": "0..2" }), migrations);
    let p = plan_of(&o, bounded(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities have more than 2 owns links (card 0..2): add keep_latest, delete_links or acknowledge with \
          check card"]
    );
    assert_eq!(p.issue_samples[0].sample, ["person:a"]);
    only_its_check_acknowledges(&o, "card", "1 entities keep more than 2 owns links", bounded);
    let deleted = plan_of(&o, bounded(json!([{ "action": "delete_links" }])));
    assert!(deleted.applicable() && deleted.migration.links_deleted == 1, "{deleted:?}");
    let latest = bounded(json!([{ "action": "keep_latest" }]));
    o.schema_apply(&ctx(), set(json!({ "changes": [latest] }))).unwrap();
    assert_eq!(owned_by(&o, "person:a"), 2);
    assert_eq!(owned_by(&o, "person:b"), 1);
}

#[test]
fn a_new_inverse_card_maximum_counts_the_links_that_end_at_an_object() {
    let o = ownership();
    let bounded = |migrations: Value| put_link(&o, "owns", json!({ "inverse_card": "0..1" }), migrations);
    let p = plan_of(&o, bounded(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities are the target of more than 1 owns links (inverse_card 0..1): add keep_latest, delete_links or \
          acknowledge with check card"]
    );
    assert_eq!(p.issue_samples[0].sample, ["project:p1"]);
    let latest = plan_of(&o, bounded(json!([{ "action": "keep_latest" }])));
    assert!(latest.applicable() && latest.migration.links_deleted == 1, "{latest:?}");
}

#[test]
fn a_new_card_minimum_is_resolved_only_by_an_acknowledgement() {
    let o = ownership();
    let needed = |migrations: Value| put_link(&o, "belongs_to", json!({ "card": "1.." }), migrations);
    let p = plan_of(&o, needed(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities have fewer than 1 belongs_to links (card 1..): fix the data first, or add acknowledge with \
          check card"]
    );
    assert_eq!(p.issue_samples[0].sample, ["ticket:t2"]);
    for removal in ["keep_latest", "delete_links"] {
        let p = plan_of(&o, needed(json!([{ "action": removal }])));
        assert!(!p.applicable(), "{removal} cannot add the missing link: {p:?}");
    }
    only_its_check_acknowledges(&o, "card", "1 entities keep fewer than 1 belongs_to links", needed);
}

#[test]
fn a_type_that_starts_to_implement_an_interface_comes_under_its_link_minimum() {
    let o = ownership();
    let implements = |migrations: Value| put_type(&o, "doc", json!({ "implements": ["reviewable"] }), migrations);
    let p = plan_of(&o, implements(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities have fewer than 1 reviewed_by links (card 1..): fix the data first, or add acknowledge with \
          check card"]
    );
    assert_eq!(p.issue_samples[0].change, Some(0));
    only_its_check_acknowledges(&o, "card", "keep fewer than 1 reviewed_by links", implements);
}

// ── acknowledge ──────────────────────────────────────────────────────────

#[test]
fn an_acknowledge_with_an_unknown_check_is_a_plan_error() {
    let o = people_with_a_shared_email();
    let p = plan_of(
        &o,
        put_type(&o, "person", json!({ "unique": [["email"]] }), json!([{ "action": "acknowledge", "check": "uniq" }])),
    );
    assert!(!p.valid);
    assert!(
        p.errors.contains(
            &"acknowledge: unknown check uniq (one of unique_conflict, undeclared_property, link_properties, card)"
                .to_string()
        ),
        "{:?}",
        p.errors
    );
}

#[test]
fn a_checked_acknowledge_needs_the_typed_writer() {
    let checked = set(json!({ "changes": [], "migrations": [{ "action": "acknowledge", "check": "card" }] }));
    assert_eq!(checked.min_writer(), Some(onto_core::schema::TYPED_WRITER));
    let bare = set(json!({ "changes": [], "migrations": [{ "action": "acknowledge" }] }));
    assert_eq!(bare.min_writer(), None);
}

// ── loosening ────────────────────────────────────────────────────────────

const TYPED: &str = r#"
[object_types.person]
unique = [["email"]]
properties.email = { type = "string" }
properties.age = { type = "int", min = 0, max = 150 }
properties.tags = { type = "list", items = "string" }

[object_types.vendor]
closed = true
properties.name = { type = "string" }

[object_types.project]

[link_types.owns]
from = ["person"]
to = ["project"]
closed = true
card = "0..2"
inverse_card = "0..1"
properties.since = { type = "date" }
"#;

/// `change` is not breaking, names `reason`, and makes the plan at least
/// medium risk with a risk reason that names it too.
fn loosens(o: &Ontology, change: Value, reason: &str) {
    let p = plan_of(o, change);
    assert!(p.applicable() && !p.breaking, "{p:?}");
    assert!(p.changes[0].reasons.iter().any(|r| r == reason), "{:?}", p.changes[0].reasons);
    assert!(p.risk >= Risk::Medium, "{:?}", p.risk_reasons);
    assert!(p.risk_reasons.iter().any(|r| r.contains(reason)), "{:?}", p.risk_reasons);
}

#[test]
fn removing_or_loosening_an_enforced_declaration_is_visible() {
    let o = world(TYPED);
    loosens(&o, put_type(&o, "person", json!({ "unique": [] }), json!([])), "drops unique (email) of person");
    loosens(&o, put_type(&o, "vendor", json!({ "closed": false }), json!([])), "opens closed type vendor");
    loosens(&o, put_link(&o, "owns", json!({ "closed": null }), json!([])), "opens closed link type owns");
    loosens(&o, put_link(&o, "owns", json!({ "card": "0..5" }), json!([])), "loosens card of owns from 0..2 to 0..5");
    loosens(&o, put_link(&o, "owns", json!({ "inverse_card": null }), json!([])), "drops inverse_card 0..1 of owns");
    loosens(&o, put_link(&o, "owns", json!({ "properties": {} }), json!([])), "drops link property since of owns");
    let age = json!({ "op": "put_property", "object_type": "person", "name": "age",
        "def": { "type": "int", "min": -5 } });
    loosens(&o, age.clone(), "lowers min of person.age from 0 to -5");
    loosens(&o, age, "drops max 150 of person.age");
    let tags = json!({ "op": "put_property", "object_type": "person", "name": "tags", "def": { "type": "list" } });
    loosens(&o, tags, "drops items (string) of person.tags");
    // Tightening and editing leave no such reason.
    let p = plan_of(&o, put_type(&o, "vendor", json!({ "description": "Supplier." }), json!([])));
    assert!(p.changes[0].reasons.is_empty() && p.risk == Risk::Low, "{p:?}");
}

const LAYERED: &str = r#"
[interfaces.aged]
properties.age = { type = "int", min = 0 }

[object_types.party]
properties.age = { type = "int", min = 0, max = 150 }

[object_types.person]
extends = "party"

[object_types.citizen]
implements = ["aged"]

[object_types.strict]
properties.age = { type = "int", min = 0 }

[object_types.lax]
properties.age = { type = "int" }

[object_types.pupil]
extends = "strict"

[object_types.member]
extends = "pupil"

[object_types.other]
properties.y = { type = "string" }

[link_types.member_of]
properties.role = { type = "enum", values = ["lead", "member"] }
properties.weight = { type = "int" }
properties.code = { type = "string", pattern = "^[A-Z]+$", max_length = 3 }
"#;

#[test]
fn a_loosening_through_an_override_an_interface_or_a_new_parent_is_visible() {
    let o = world(LAYERED);
    let plain_age =
        |ty: &str| json!({ "op": "put_property", "object_type": ty, "name": "age", "def": { "type": "int" } });
    // A subtype that overrides a stricter inherited definition.
    loosens(&o, plain_age("person"), "drops min 0 of person.age");
    loosens(&o, plain_age("person"), "drops max 150 of person.age");
    // A type that overrides its interface's definition.
    loosens(&o, plain_age("citizen"), "drops min 0 of citizen.age");
    // A type that moves to a looser parent: named once, where it moves,
    // not again on the subtype below it.
    let p = plan_of(&o, put_type(&o, "pupil", json!({ "extends": "lax" }), json!([])));
    assert!(p.changes[0].reasons.contains(&"drops min 0 of pupil.age".to_string()), "{:?}", p.changes);
    assert!(!p.changes[0].reasons.iter().any(|r| r.contains("member.age")), "{:?}", p.changes);
    assert!(p.risk_reasons.iter().any(|r| r.contains("drops min 0 of pupil.age")), "{:?}", p.risk_reasons);
    // Widening a link property's own rules loosens an enforced declaration (D4).
    let widened = put_link(
        &o,
        "member_of",
        json!({ "properties": { "role": { "type": "string" }, "weight": { "type": "json" },
            "code": { "type": "string" } } }),
        json!([]),
    );
    for reason in [
        "widens link member_of.role from enum to string",
        "widens link member_of.weight from int to json",
        "drops pattern of link member_of.code",
        "drops max_length 3 of link member_of.code",
    ] {
        loosens(&o, widened.clone(), reason);
    }
    let more = put_link(
        &o,
        "member_of",
        json!({ "properties": { "role": { "type": "enum", "values": ["lead", "member", "guest"] },
            "weight": { "type": "int" }, "code": { "type": "string", "pattern": "^[A-Z]+$", "max_length": 3 } } }),
        json!([]),
    );
    loosens(&o, more, "adds values guest to link member_of.role");
}

#[test]
fn a_subtype_that_leaves_a_unique_parent_carries_the_reason_not_an_earlier_change() {
    let o = world(&format!("{ACCOUNTS}extends = \"account\"\n"));
    assert_eq!(o.schema().object_types["admin_account"].extends.as_deref(), Some("account"));
    let unrelated =
        json!({ "op": "put_property", "object_type": "account", "name": "note", "def": { "type": "string" } });
    let left = put_type(&o, "admin_account", json!({ "extends": null }), json!([]));
    let p = o.schema_plan(&admin(), &set(json!({ "changes": [unrelated, left] }))).unwrap();
    let reason = "takes admin_account out of unique (email) of account";
    assert!(p.changes[0].reasons.is_empty(), "{:?}", p.changes);
    assert!(p.changes[1].reasons.contains(&reason.to_string()), "{:?}", p.changes);
    assert!(p.risk_reasons.iter().any(|r| r.contains(reason) && r.contains("admin_account")), "{:?}", p.risk_reasons);
}

// ── property renames and deletes ─────────────────────────────────────────

const STAFF: &str = r#"
[object_types.person]
unique = [["email"]]
properties.email = { type = "string" }

[object_types.employee]
extends = "person"
unique = [["email", "team"]]
properties.team = { type = "string" }

[object_types.contractor]
extends = "person"
unique = [["email"]]
properties.email = { type = "string", description = "Agency address." }
"#;

#[test]
fn renaming_a_property_renames_it_in_unique_tuples_where_it_is_inherited() {
    let o = world(STAFF);
    // Shared values accepted before (acknowledged) do not come back with the rename.
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(EntityInput::new("employee", "e1", "E1").prop("email", "x@test").prop("team", "core")),
            Mutation::Upsert(EntityInput::new("contractor", "c1", "C1").prop("email", "c@test")),
        ],
    )
    .unwrap();
    let rename = set(json!({ "changes": [
        { "op": "rename_property", "object_type": "person", "from": "email", "to": "mail" } ] }));
    let p = o.schema_plan(&admin(), &rename).unwrap();
    assert!(p.applicable() && p.issue_samples.is_empty(), "{p:?}");
    o.schema_apply(&ctx(), rename).unwrap();
    let s = o.schema();
    assert_eq!(s.object_types["person"].unique, [["mail"]]);
    assert_eq!(s.object_types["employee"].unique, [["mail", "team"]]);
    assert_eq!(s.object_types["contractor"].unique, [["email"]], "contractor declares its own email");
    assert_eq!(o.get(&admin(), "employee:e1").unwrap().props["mail"], json!("x@test"));
}

const MAILBOXES: &str = r#"
[object_types.party]
unique = [["email"]]
properties.email = { type = "string" }

[object_types.person]
extends = "party"
properties.mail = { type = "string" }

[object_types.org]
properties.mail = { type = "string" }

[object_types.vendor]
extends = "org"
properties.email = { type = "string" }
"#;

#[test]
fn a_property_cannot_be_renamed_onto_a_name_its_objects_already_have() {
    let o = world(MAILBOXES);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(EntityInput::new("person", "p1", "P1").prop("email", "a@x").prop("mail", "same@x")),
            Mutation::Upsert(EntityInput::new("person", "p2", "P2").prop("email", "b@x").prop("mail", "same@x")),
        ],
    )
    .unwrap();
    // The moved values would overwrite the stored emails and share party's
    // unique tuple unjudged.
    let rename = |ty: &str, from: &str, to: &str| {
        set(json!({ "changes": [{ "op": "rename_property", "object_type": ty, "from": from, "to": to }] }))
    };
    let p = o.schema_plan(&admin(), &rename("person", "mail", "email")).unwrap();
    assert!(!p.valid && p.errors.iter().any(|e| e.contains("person already has email (declared by party)")), "{p:?}");
    assert!(o.schema_apply(&ctx(), rename("person", "mail", "email")).is_err());
    assert_eq!(o.get(&admin(), "person:p1").unwrap().props["email"], json!("a@x"));
    // A subtype that declares the name itself would have its values overwritten too.
    let p = o.schema_plan(&admin(), &rename("org", "mail", "email")).unwrap();
    assert!(!p.valid && p.errors.iter().any(|e| e.contains("org already has email (declared by vendor)")), "{p:?}");
    // A name no object has yet is free.
    assert!(o.schema_plan(&admin(), &rename("person", "mail", "inbox")).unwrap().applicable());
}

#[test]
fn a_rename_keeps_acknowledged_shared_values_acknowledged() {
    let o = people_with_a_shared_email();
    let ack = json!([{ "action": "acknowledge", "check": "unique_conflict" }]);
    o.schema_apply(&ctx(), set(json!({ "changes": [put_type(&o, "person", json!({ "unique": [["email"]] }), ack)] })))
        .unwrap();
    for change in [
        json!({ "op": "rename_property", "object_type": "person", "from": "email", "to": "mail" }),
        json!({ "op": "rename_object_type", "from": "person", "to": "member" }),
    ] {
        let p = plan_of(&o, change.clone());
        assert!(p.applicable() && p.issue_samples.is_empty(), "{change}: {p:?}");
    }
}

#[test]
fn renaming_a_link_type_keeps_acknowledged_links_acknowledged() {
    let o = ownership();
    let typed = put_link(
        &o,
        "owns",
        json!({ "card": "0..2", "properties": { "since": { "type": "date" } } }),
        json!([{ "action": "acknowledge", "check": "card" }, { "action": "acknowledge", "check": "link_properties" }]),
    );
    o.schema_apply(&ctx(), set(json!({ "changes": [typed] }))).unwrap();
    let rename = set(json!({ "changes": [ { "op": "rename_link_type", "from": "owns", "to": "holds" } ] }));
    let p = o.schema_plan(&admin(), &rename).unwrap();
    assert!(p.applicable() && p.issue_samples.is_empty(), "{p:?}");
    o.schema_apply(&ctx(), rename).unwrap();
    assert_eq!(o.neighbors(&admin(), "person:a", Some("holds")).unwrap().len(), 3);
}

#[test]
fn deleting_a_property_drops_the_unique_tuples_that_name_it() {
    let o = world(STAFF);
    let delete = set(json!({ "changes": [ { "op": "delete_property", "object_type": "person", "name": "email" } ] }));
    let p = o.schema_plan(&admin(), &delete).unwrap();
    assert!(p.applicable(), "{p:?}");
    for tuple in ["unique (email) of person", "unique (email, team) of employee"] {
        assert!(p.warnings.contains(&format!("delete_property person.email drops {tuple}")), "{:?}", p.warnings);
        assert!(p.changes[0].reasons.contains(&format!("drops {tuple}")), "{:?}", p.changes[0].reasons);
    }
    o.schema_apply(&ctx(), delete).unwrap();
    let s = o.schema();
    assert!(s.object_types["person"].unique.is_empty() && s.object_types["employee"].unique.is_empty());
    assert_eq!(s.object_types["contractor"].unique, [["email"]], "contractor's own email stays");
}

// ── replays (D6) ─────────────────────────────────────────────────────────

const GADGETS: &str = r#"
[object_types.gadget]
properties.color = { type = "string" }
properties.serial = { type = "string" }

[object_types.device]
closed = true
properties.serial = { type = "string", required = true }
"#;

#[test]
fn a_retype_into_a_closed_kind_is_judged_by_the_plan_and_the_dry_run_keeps_the_older_rules() {
    let o = world(GADGETS);
    o.upsert(&ctx(), EntityInput::new("gadget", "g1", "G1").prop("color", "red")).unwrap();
    let retype = |migrations: Value| {
        let mut all = json!([{ "action": "retype", "to": "device" }]);
        all.as_array_mut().unwrap().extend(migrations.as_array().cloned().unwrap_or_default());
        set(json!({ "changes": [ { "op": "delete_object_type", "name": "gadget", "migrations": all } ] }))
    };
    // The moved object brings a value closed device does not declare...
    let p = o.schema_plan(&admin(), &retype(json!([]))).unwrap();
    assert_eq!(
        p.needs_migration,
        ["1 device entities hold color, which closed device does not declare: add drop_values or acknowledge with \
          check undeclared_property"]
    );
    assert_eq!(p.issue_samples[0].change, Some(0), "attributed to the change that retypes into device");
    // ...and the migration's dry run still applies the older rules: the
    // re-created object lacks a required property.
    let acknowledged = json!([{ "action": "acknowledge", "check": "undeclared_property" }]);
    let p = o.schema_plan(&admin(), &retype(acknowledged.clone())).unwrap();
    assert!(!p.valid, "{p:?}");
    assert!(
        p.errors.iter().any(|e| e.starts_with("migration does not validate") && e.contains("serial")),
        "{:?}",
        p.errors
    );
    o.upsert(&ctx(), EntityInput::new("gadget", "g1", "G1").prop("color", "red").prop("serial", "s1")).unwrap();
    o.schema_apply(&ctx(), retype(acknowledged)).unwrap();
    // The acknowledged value moved unjudged (D6); writes after it are judged.
    assert_eq!(o.get(&admin(), "device:g1").unwrap().props["color"], json!("red"));
    let e = o.upsert(&ctx(), EntityInput::new("device", "g1", "G1").prop("color", "blue")).unwrap_err();
    assert_eq!(e.check(), Some("undeclared_property"), "{e}");
}

// ── migrations under rules that stay (D6) ───────────────────────────────

/// `change`'s migrations: `first`, then `more`.
fn with(first: Value, more: Value) -> Value {
    let mut all = first;
    if let (Some(all), Some(more)) = (all.as_array_mut(), more.as_array()) {
        all.extend(more.iter().cloned());
    }
    all
}

const REVIEWS: &str = r#"
[object_types.person]
[object_types.doc]

[link_types.reviewed_by]
from = ["doc"]
to = ["person"]
card = "1.."
"#;

#[test]
fn links_a_migration_deletes_below_an_unchanged_minimum_need_the_card_check() {
    let o = world(REVIEWS);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(EntityInput::new("person", "a", "A")),
            Mutation::Upsert(EntityInput::new("doc", "d1", "D1").link("reviewed_by", "person:a")),
            Mutation::Upsert(EntityInput::new("doc", "d2", "D2").link("reviewed_by", "person:a")),
        ],
    )
    .unwrap();
    // d1's only review carries a property the typed link type refuses.
    o.apply(&ctx(), vec![link_with("doc:d1", "reviewed_by", "person:a", json!({ "since": "soon" }))]).unwrap();
    let typed = |migrations: Value| {
        let all = with(json!([{ "action": "delete_links" }]), migrations);
        put_link(&o, "reviewed_by", json!({ "properties": { "since": { "type": "date" } } }), all)
    };
    // The minimum stays as it was, but the replay would leave d1 below it
    // unjudged: the plan holds it to the bound.
    let p = plan_of(&o, typed(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities have fewer than 1 reviewed_by links (card 1..): fix the data first, or add acknowledge with \
          check card"]
    );
    let card = p.issue_samples.iter().find(|s| s.check == "card").expect("a card issue");
    assert_eq!((card.change, card.sample.as_slice()), (Some(0), ["doc:d1".to_string()].as_slice()));
    only_its_check_acknowledges(&o, "card", "1 entities keep fewer than 1 reviewed_by links", typed);
    let acknowledged = typed(json!([{ "action": "acknowledge", "check": "card" }]));
    o.schema_apply(&ctx(), set(json!({ "changes": [acknowledged] }))).unwrap();
    assert!(o.neighbors(&admin(), "doc:d1", Some("reviewed_by")).unwrap().is_empty());
    assert_eq!(o.neighbors(&admin(), "doc:d2", Some("reviewed_by")).unwrap().len(), 1);
}

const HANDOVER: &str = r#"
[object_types.person]
[object_types.project]

[link_types.leads]
from = ["person"]
to = ["project"]
card = "0..1"
closed = true

[link_types.drives]
from = ["person"]
to = ["project"]
"#;

#[test]
fn links_a_migration_moves_into_a_bounded_closed_type_are_judged_by_its_rules() {
    let o = world(HANDOVER);
    let new = |kind: &str, key: &str| Mutation::Upsert(EntityInput::new(kind, key, key));
    o.apply(
        &ctx(),
        vec![new("person", "a"), new("person", "b"), new("project", "p1"), new("project", "p2"), new("project", "p3")],
    )
    .unwrap();
    o.apply(
        &ctx(),
        vec![
            link_with("person:a", "leads", "project:p1", json!({})),
            link_with("person:a", "drives", "project:p2", json!({})),
            link_with("person:b", "drives", "project:p3", json!({ "note": "interim" })),
        ],
    )
    .unwrap();
    let retire = |migrations: Value| {
        let all = with(json!([{ "action": "move_links", "to": "leads" }]), migrations);
        json!({ "op": "delete_link_type", "name": "drives", "migrations": all })
    };
    let p = plan_of(&o, retire(json!([])));
    assert_eq!(
        p.needs_migration,
        [
            "1 leads links hold properties that link type leads does not accept: add delete_links or acknowledge \
             with check link_properties",
            "1 entities have more than 1 leads links (card 0..1): add keep_latest, delete_links or acknowledge with \
             check card",
        ]
    );
    assert!(p.issue_samples.iter().all(|s| s.change == Some(0)), "{:?}", p.issue_samples);
    let resolved = retire(json!([
        { "action": "keep_latest", "rel": "leads" },
        { "action": "acknowledge", "check": "link_properties" } ]));
    let p = plan_of(&o, resolved.clone());
    assert!(p.applicable(), "{p:?}");
    assert!(!p.warnings.iter().any(|w| w.contains("matches no affected data")), "{:?}", p.warnings);
    o.schema_apply(&ctx(), set(json!({ "changes": [resolved] }))).unwrap();
    assert_eq!(o.neighbors(&admin(), "person:a", Some("leads")).unwrap().len(), 1);
    assert_eq!(o.neighbors(&admin(), "person:b", Some("leads")).unwrap().len(), 1, "acknowledged");
}

const OWNED_GADGETS: &str = r#"
[object_types.person]
[object_types.gadget]
[object_types.device]

[link_types.owned_by]
from = ["device"]
to = ["person"]
card = "1.."
"#;

#[test]
fn a_retype_into_an_allowed_end_comes_under_its_minimum() {
    let o = world(OWNED_GADGETS);
    o.upsert(&ctx(), EntityInput::new("gadget", "g1", "G1")).unwrap();
    let reason = "1 entities have fewer than 1 owned_by links (card 1..)";
    let retype = |migrations: Value| {
        let all = with(json!([{ "action": "retype", "to": "device" }]), migrations);
        json!({ "op": "delete_object_type", "name": "gadget", "migrations": all })
    };
    let p = plan_of(&o, retype(json!([])));
    assert_eq!(p.needs_migration, [format!("{reason}: fix the data first, or add acknowledge with check card")]);
    only_its_check_acknowledges(&o, "card", "1 entities keep fewer than 1 owned_by links", retype);
    // A retype given for the whole set names the change it resolves.
    let whole = set(json!({ "changes": [ { "op": "delete_object_type", "name": "gadget" } ],
        "migrations": [{ "action": "retype", "kind": "gadget", "to": "device" }] }));
    let p = o.schema_plan(&admin(), &whole).unwrap();
    assert_eq!(p.issue_samples[0].change, Some(0));
    assert!(p.changes[0].reasons.contains(&reason.to_string()), "{:?}", p.changes);
}

#[test]
fn tightening_a_bound_reports_objects_already_past_the_old_one() {
    let o = ownership();
    let acknowledged =
        put_link(&o, "owns", json!({ "card": "0..2" }), json!([{ "action": "acknowledge", "check": "card" }]));
    o.schema_apply(&ctx(), set(json!({ "changes": [acknowledged] }))).unwrap();
    // person:a holds 3 links: accepted above 2, not above 1.
    let tighter = |migrations: Value| put_link(&o, "owns", json!({ "card": "0..1" }), migrations);
    let p = plan_of(&o, tighter(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities have more than 1 owns links (card 0..1): add keep_latest, delete_links or acknowledge with \
          check card"]
    );
    assert_eq!(p.issue_samples[0].sample, ["person:a"]);
    only_its_check_acknowledges(&o, "card", "1 entities keep more than 1 owns links", tighter);
    // Renamed in the same set, the tighter bound is the put's issue.
    let mut def = serde_json::to_value(&o.schema().link_types["owns"]).unwrap();
    def["card"] = json!("0..1");
    let renamed = set(json!({ "changes": [
        { "op": "rename_link_type", "from": "owns", "to": "holds" },
        { "op": "put_link_type", "name": "holds", "def": def } ] }));
    let p = o.schema_plan(&admin(), &renamed).unwrap();
    assert_eq!(p.issue_samples.iter().map(|s| s.change).collect::<Vec<_>>(), [Some(1)], "{:?}", p.issue_samples);
}

const CODED: &str = r#"
[object_types.person]
unique = [["code"]]
properties.code = { type = "string" }

[object_types.seat]
unique = [["number"]]
properties.number = { type = "string" }
"#;

#[test]
fn values_a_migration_writes_into_a_unique_member_are_judged_by_the_tuple() {
    let o = world(CODED);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(EntityInput::new("person", "p1", "P1").prop("code", "toolong1")),
            Mutation::Upsert(EntityInput::new("person", "p2", "P2").prop("code", "toolong2")),
            Mutation::Upsert(EntityInput::new("person", "p3", "P3").prop("code", "ok")),
            Mutation::Upsert(EntityInput::new("seat", "s1", "S1").prop("number", "7")),
            Mutation::Upsert(EntityInput::new("seat", "s2", "S2").prop("number", " 7")),
            Mutation::Upsert(EntityInput::new("seat", "s3", "S3").prop("number", "8")),
        ],
    )
    .unwrap();
    // A set_default gives two codes the same value under the unchanged tuple.
    let shorter = |migrations: Value| {
        let def = json!({ "type": "string", "max_length": 5 });
        json!({ "op": "put_property", "object_type": "person", "name": "code", "def": def, "migrations": migrations })
    };
    let fill = json!([{ "action": "set_default", "value": "XXXXX" }]);
    let p = plan_of(&o, shorter(fill.clone()));
    assert_eq!(
        p.needs_migration,
        ["2 entities share unique (code) of person in their workspace (1 group): fix the data first, or add \
          acknowledge with check unique_conflict"]
    );
    assert_eq!(
        (p.issue_samples[0].change, p.issue_samples[0].sample.as_slice()),
        (Some(0), ["person:p1".to_string(), "person:p2".to_string()].as_slice())
    );
    only_its_check_acknowledges(&o, "unique_conflict", "2 entities keep sharing unique (code) of person", |more| {
        shorter(with(fill.clone(), more))
    });
    assert!(plan_of(&o, shorter(json!([{ "action": "drop_values" }]))).applicable(), "a dropped value shares nothing");
    // So does a convert: " 7" and "7" are both 7.
    let numeric = json!({ "op": "put_property", "object_type": "seat", "name": "number", "def": { "type": "int" },
        "migrations": [{ "action": "convert" }] });
    assert_eq!(
        plan_of(&o, numeric).needs_migration,
        ["2 entities share unique (number) of seat in their workspace (1 group): fix the data first, or add \
          acknowledge with check unique_conflict"]
    );
}

// ── rules in effect, and what a reader may see ──────────────────────────

const PARTIES: &str = r#"
[object_types.party]
properties.email = { type = "string" }
properties.team = { type = "string" }

[object_types.person]
extends = "party"

[object_types.employee]
extends = "person"
"#;

/// Two employees sharing email and team, accepted under `tuples` on person.
fn parties_with_an_acknowledged_pair(tuples: Value) -> Ontology {
    let o = world(PARTIES);
    let employee = |key: &str| EntityInput::new("employee", key, key).prop("email", "x@test").prop("team", "core");
    o.apply(&ctx(), vec![Mutation::Upsert(employee("e1")), Mutation::Upsert(employee("e2"))]).unwrap();
    let ack = json!([{ "action": "acknowledge", "check": "unique_conflict" }]);
    o.schema_apply(&ctx(), set(json!({ "changes": [put_type(&o, "person", json!({ "unique": tuples }), ack)] })))
        .unwrap();
    o
}

/// The plan of `set` breaks nothing, finds no issue and names no loosening.
fn no_effective_change(o: &Ontology, set: &SchemaChangeSet) {
    let p = o.schema_plan(&admin(), set).unwrap();
    assert!(p.applicable() && !p.breaking && p.issue_samples.is_empty(), "{p:?}");
    assert!(p.changes.iter().all(|c| c.reasons.is_empty()), "{:?}", p.changes);
}

#[test]
fn a_tuple_already_in_effect_keeps_acknowledged_data_acknowledged() {
    let o = parties_with_an_acknowledged_pair(json!([["email"]]));
    let one = |change: Value| set(json!({ "changes": [change] }));
    // A subtype restating the tuple, or one over more members (sharing
    // them shares the email)...
    no_effective_change(&o, &one(put_type(&o, "employee", json!({ "unique": [["email"]] }), json!([]))));
    no_effective_change(
        &o,
        &one(put_type(&o, "person", json!({ "unique": [["email"], ["email", "team"]] }), json!([]))),
    );
    // ...or the tuple moved to the parent: its acknowledged pair stays
    // acknowledged and nothing is dropped.
    let moved = set(json!({ "changes": [
        put_type(&o, "party", json!({ "unique": [["email"]] }), json!([])),
        put_type(&o, "person", json!({ "unique": [] }), json!([])) ] }));
    no_effective_change(&o, &moved);
    // A party sharing the email is a group the wider scope makes: the party
    // shares it anew, the acknowledged pair shared it before.
    o.upsert(&ctx(), EntityInput::new("party", "q", "Q").prop("email", "x@test")).unwrap();
    let p = o.schema_plan(&admin(), &moved).unwrap();
    assert_eq!(
        p.needs_migration,
        ["1 entities share unique (email) of party in their workspace (1 group; 2 more accepted before): fix the \
          data first, or add acknowledge with check unique_conflict"]
    );
    assert_eq!(p.issue_samples[0].sample, ["party:q"]);
    // A reordered tuple is the same rule.
    let o = parties_with_an_acknowledged_pair(json!([["email", "team"]]));
    no_effective_change(&o, &one(put_type(&o, "person", json!({ "unique": [["team", "email"]] }), json!([]))));
}

#[test]
fn a_closed_type_names_no_property_the_planner_cannot_read() {
    let o = world(VENDORS);
    let restricted = EntityInput::new("vendor", "v1", "V1")
        .prop("merger_codename", "lark")
        .prop("visibility", "restricted")
        .prop("acl", json!(["person:boss"]));
    o.upsert(&ctx(), restricted).unwrap();
    o.upsert(&ctx(), EntityInput::new("vendor", "v2", "V2").prop("color", "red")).unwrap();
    let close =
        |migrations: Value| set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), migrations)] }));
    let eve = Principal::member("eve", "default");
    let p = o.schema_plan(&eve, &close(json!([]))).unwrap();
    assert_eq!(
        p.needs_migration,
        [
            "1 vendor entities hold color, which closed vendor does not declare: add drop_values or acknowledge with \
             check undeclared_property",
            "1 vendor entities hold properties that closed vendor does not declare: add drop_values or acknowledge \
             with check undeclared_property",
        ]
    );
    assert!(!serde_json::to_string(&p).unwrap().contains("merger_codename"), "{p:?}");
    let p = o.schema_plan(&admin(), &close(json!([]))).unwrap();
    assert!(p.needs_migration.iter().any(|n| n.starts_with("1 vendor entities hold merger_codename,")), "{p:?}");
    // The plan resolves alike for every reader.
    let dropped = close(json!([
        { "action": "drop_values", "property": "color" },
        { "action": "drop_values", "property": "merger_codename" } ]));
    let color_only = close(json!([{ "action": "drop_values", "property": "color" }]));
    for reader in [&eve, &admin()] {
        assert!(o.schema_plan(reader, &dropped).unwrap().applicable());
        assert!(!o.schema_plan(reader, &color_only).unwrap().applicable());
    }
}

const GADGET_COLORS: &str = r#"
[object_types.gadget]
properties.color = { type = "string" }

[object_types.device]
closed = true
properties.serial = { type = "string" }
"#;

#[test]
fn values_a_retype_moves_into_a_closed_kind_are_dropped_by_the_stored_kind_too() {
    let o = world(GADGET_COLORS);
    o.upsert(&ctx(), EntityInput::new("gadget", "g1", "G1").prop("color", "red")).unwrap();
    // drop_values on the delete selects gadget, the kind the value is stored under.
    let retype = json!({ "op": "delete_object_type", "name": "gadget", "migrations": [
        { "action": "retype", "to": "device" }, { "action": "drop_values", "property": "color" } ] });
    let p = plan_of(&o, retype.clone());
    assert!(p.applicable(), "{p:?}");
    assert!(!p.warnings.iter().any(|w| w.contains("matches no affected data")), "{:?}", p.warnings);
    // A retype given for the whole set names the change it resolves.
    let whole = set(json!({ "changes": [ { "op": "delete_object_type", "name": "gadget" } ],
        "migrations": [{ "action": "retype", "kind": "gadget", "to": "device" }] }));
    let p = o.schema_plan(&admin(), &whole).unwrap();
    assert_eq!(p.issue_samples[0].change, Some(0));
    assert!(p.changes[0].reasons.contains(&p.issue_samples[0].reason), "{:?}", p.changes);
    o.schema_apply(&ctx(), set(json!({ "changes": [retype] }))).unwrap();
    assert_eq!(o.get(&admin(), "device:g1").unwrap().props.get("color"), None);
}

const FAXES: &str = r#"
[object_types.vendor]
properties.name = { type = "string" }
properties.fax = { type = "string" }
"#;

#[test]
fn a_property_removed_from_a_closed_type_needs_the_undeclared_property_check() {
    let o = world(FAXES);
    o.upsert(&ctx(), EntityInput::new("vendor", "v1", "V1").prop("fax", "123")).unwrap();
    let needs_check = |p: &SchemaPlan| {
        assert!(!p.applicable(), "{p:?}");
        assert!(
            p.needs_migration.iter().any(|n| n.starts_with("1 vendor entities hold fax, which closed vendor does not")),
            "{:?}",
            p.needs_migration
        );
    };
    let bare = json!([{ "action": "acknowledge" }]);
    let both = json!([{ "action": "acknowledge" }, { "action": "acknowledge", "check": "undeclared_property" }]);
    // Closing the type and removing fax in one change: a bare acknowledge
    // keeps fax as untyped data, which closed vendor refuses.
    let mut def = serde_json::to_value(&o.schema().object_types["vendor"]).unwrap();
    def["closed"] = json!(true);
    def["properties"].as_object_mut().unwrap().remove("fax");
    let close =
        |migrations: Value| json!({ "op": "put_object_type", "name": "vendor", "def": def, "migrations": migrations });
    needs_check(&plan_of(&o, close(bare.clone())));
    assert!(plan_of(&o, close(both.clone())).applicable());
    assert!(plan_of(&o, close(json!([{ "action": "drop_values", "property": "fax" }]))).applicable());
    // So does removing it from a type closed already.
    o.schema_apply(&ctx(), set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), json!([]))] })))
        .unwrap();
    let delete = |migrations: Value| json!({ "op": "delete_property", "object_type": "vendor", "name": "fax", "migrations": migrations });
    needs_check(&plan_of(&o, delete(bare)));
    assert!(plan_of(&o, delete(both)).applicable());
}

// ── what the verifier of stage 3 found ──────────────────────────────────

const NOTES: &str = r#"
[object_types.person]
[object_types.project]

[link_types.owns]
from = ["person"]
to = ["project"]
"#;

#[test]
fn a_link_acknowledged_for_one_property_is_judged_again_for_another() {
    let o = world(NOTES);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(EntityInput::new("person", "a", "A")),
            Mutation::Upsert(EntityInput::new("project", "p1", "P1")),
        ],
    )
    .unwrap();
    o.apply(&ctx(), vec![link_with("person:a", "owns", "project:p1", json!({ "note": "n", "since": "x" }))]).unwrap();
    // Closed with since declared: note is accepted (acknowledged), since fits.
    let closed = put_link(
        &o,
        "owns",
        json!({ "closed": true, "properties": { "since": { "type": "string" } } }),
        json!([{ "action": "acknowledge", "check": "link_properties" }]),
    );
    o.schema_apply(&ctx(), set(json!({ "changes": [closed] }))).unwrap();
    // since as a date refuses the value that fitted before: the link is an
    // issue again, though note had made it a misfit already.
    let dated =
        |migrations: Value| put_link(&o, "owns", json!({ "properties": { "since": { "type": "date" } } }), migrations);
    let p = plan_of(&o, dated(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 owns links hold properties that link type owns does not accept: add delete_links or acknowledge with \
          check link_properties"]
    );
    only_its_check_acknowledges(&o, "link_properties", "1 owns links keep properties that do not fit", dated);
    // A rule that stays finds nothing, the acknowledged note included.
    let p = plan_of(&o, put_link(&o, "owns", json!({ "description": "Who owns what." }), json!([])));
    assert!(p.applicable() && !p.breaking && p.issue_samples.is_empty(), "{p:?}");
}

const TEMPORARY_REVIEWERS: &str = r#"
[object_types.person]
[object_types.temp]
[object_types.doc]

[link_types.reviewed_by]
from = ["doc"]
card = "1.."
"#;

#[test]
fn an_issue_under_a_rule_that_stays_goes_with_the_migration_that_moves_the_data() {
    let o = world(TEMPORARY_REVIEWERS);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(EntityInput::new("temp", "t1", "T1")),
            Mutation::Upsert(EntityInput::new("doc", "d1", "D1").link("reviewed_by", "temp:t1")),
        ],
    )
    .unwrap();
    // The link type's put changes only its description; the delete takes
    // d1's only reviewer, so the card issue is the delete's.
    let retire = |migrations: Value| {
        let all = with(json!([{ "action": "delete_entities" }]), migrations);
        set(json!({ "changes": [
            put_link(&o, "reviewed_by", json!({ "description": "Who reviewed it." }), json!([])),
            { "op": "delete_object_type", "name": "temp", "migrations": all } ] }))
    };
    let p = o.schema_plan(&admin(), &retire(json!([]))).unwrap();
    assert_eq!(p.issue_samples.iter().map(|s| (s.check.as_str(), s.change)).collect::<Vec<_>>(), [("card", Some(1))]);
    assert!(p.changes[1].reasons.contains(&p.issue_samples[0].reason), "{:?}", p.changes);
    let acknowledged = retire(json!([{ "action": "acknowledge", "check": "card" }]));
    assert!(o.schema_plan(&admin(), &acknowledged).unwrap().applicable());

    // A set_default under a tuple that stays is the issue of its change, not
    // of an unrelated put of the type.
    let o = world(CODED);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(EntityInput::new("person", "p1", "P1").prop("code", "toolong1")),
            Mutation::Upsert(EntityInput::new("person", "p2", "P2").prop("code", "toolong2")),
        ],
    )
    .unwrap();
    let shorter = |more: Value| {
        let migrations = with(json!([{ "action": "set_default", "value": "XXXXX" }]), more);
        set(json!({ "changes": [
            put_type(&o, "person", json!({ "description": "Someone." }), json!([])),
            { "op": "put_property", "object_type": "person", "name": "code",
              "def": { "type": "string", "max_length": 5 }, "migrations": migrations } ] }))
    };
    let p = o.schema_plan(&admin(), &shorter(json!([]))).unwrap();
    assert_eq!(p.issue_samples[0].change, Some(1), "{:?}", p.issue_samples);
    let acknowledged = shorter(json!([{ "action": "acknowledge", "check": "unique_conflict" }]));
    assert!(o.schema_plan(&admin(), &acknowledged).unwrap().applicable());
}

#[test]
fn keep_latest_resolves_a_card_and_an_inverse_card_maximum_together() {
    let o = world(NOTES);
    let new = |kind: &str, key: &str| Mutation::Upsert(EntityInput::new(kind, key, key));
    o.apply(&ctx(), vec![new("person", "a"), new("person", "b"), new("project", "p1"), new("project", "p2")]).unwrap();
    // Oldest first, a millisecond apart at least.
    for (from, to) in [("person:a", "project:p2"), ("person:a", "project:p1"), ("person:b", "project:p1")] {
        o.apply(&ctx(), vec![link_with(from, "owns", to, json!({}))]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let bounded =
        put_link(&o, "owns", json!({ "card": "0..1", "inverse_card": "0..1" }), json!([{ "action": "keep_latest" }]));
    let p = plan_of(&o, bounded.clone());
    assert!(p.applicable(), "{p:?}");
    // Deleting a -> p1 alone brings a under card and p1 under inverse_card.
    assert_eq!(p.migration.links_deleted, 1, "{p:?}");
    o.schema_apply(&ctx(), set(json!({ "changes": [bounded] }))).unwrap();
    let owned = |id: &str| -> Vec<String> {
        o.neighbors(&admin(), id, Some("owns")).unwrap().into_iter().map(|(_, e)| e.id).collect()
    };
    assert_eq!(owned("person:a"), ["project:p2"]);
    assert_eq!(owned("person:b"), ["project:p1"]);
}

const CLOSED_GADGETS: &str = r#"
[object_types.gadget]
properties.serial = { type = "string" }

[object_types.device]
closed = true
properties.serial = { type = "string" }
"#;

#[test]
fn a_retype_out_of_a_closed_kind_brings_its_acknowledged_values_under_the_new_rule() {
    let o = world(CLOSED_GADGETS);
    o.upsert(&ctx(), EntityInput::new("gadget", "g1", "G1").prop("serial", "s1").prop("color", "red")).unwrap();
    let close = put_type(
        &o,
        "gadget",
        json!({ "closed": true }),
        json!([{ "action": "acknowledge", "check": "undeclared_property" }]),
    );
    o.schema_apply(&ctx(), set(json!({ "changes": [close] }))).unwrap();
    // Closed gadget accepted color; closed device never did.
    let retype = |migrations: Value| {
        let all = with(json!([{ "action": "retype", "to": "device" }]), migrations);
        json!({ "op": "delete_object_type", "name": "gadget", "migrations": all })
    };
    let p = plan_of(&o, retype(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 device entities hold color, which closed device does not declare: add drop_values or acknowledge with \
          check undeclared_property"]
    );
    assert_eq!(p.issue_samples[0].change, Some(0));
    only_its_check_acknowledges(&o, "undeclared_property", "1 device entities keep undeclared color", retype);
    let dropped = retype(json!([{ "action": "drop_values", "property": "color" }]));
    assert!(plan_of(&o, dropped.clone()).applicable());
    o.schema_apply(&ctx(), set(json!({ "changes": [dropped] }))).unwrap();
    assert_eq!(o.get(&admin(), "device:g1").unwrap().props.get("color"), None);
}

const ACQUAINTANCES: &str = r#"
[object_types.person]

[link_types.knows]
from = ["person"]
to = ["person"]
card = "0..1"
"#;

#[test]
fn a_bound_that_counts_another_end_is_judged_as_new() {
    let o = world(ACQUAINTANCES);
    let new = |key: &str| Mutation::Upsert(EntityInput::new("person", key, key));
    o.apply(&ctx(), vec![new("a"), new("b"), new("c")]).unwrap();
    o.apply(&ctx(), vec![link_with("person:a", "knows", "person:b", json!({}))]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3));
    o.apply(&ctx(), vec![link_with("person:c", "knows", "person:a", json!({}))]).unwrap();
    // Each person starts at most one knows link; symmetric, the same card
    // counts the links a person takes part in at either end.
    let symmetric = |more: Value| {
        let all = with(json!([{ "action": "acknowledge", "note": "symmetry" }]), more);
        put_link(&o, "knows", json!({ "symmetric": true }), all)
    };
    let p = plan_of(&o, symmetric(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities take part in more than 1 knows links (card 0..1): add keep_latest, delete_links or \
          acknowledge with check card"]
    );
    assert_eq!(p.issue_samples[0].sample, ["person:a"]);
    assert!(plan_of(&o, symmetric(json!([{ "action": "acknowledge", "check": "card" }]))).applicable());
    let latest = plan_of(&o, symmetric(json!([{ "action": "keep_latest" }])));
    assert!(latest.applicable() && latest.migration.links_deleted == 1, "{latest:?}");
}

#[test]
fn a_stored_proposal_names_no_undeclared_property() {
    let o = world(VENDORS);
    let restricted = EntityInput::new("vendor", "v1", "V1")
        .prop("merger_codename", "lark")
        .prop("visibility", "restricted")
        .prop("acl", json!(["person:boss"]));
    o.upsert(&ctx(), restricted).unwrap();
    let close = set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), json!([]))] }));
    // The admin who proposes it may read the holder, so its own plan names it...
    assert!(serde_json::to_string(&o.schema_plan(&admin(), &close).unwrap()).unwrap().contains("merger_codename"));
    let input =
        ProposalInput { title: "Close vendor".into(), rationale: String::new(), change_set: close, source: None };
    let id = o.propose_schema(&ctx(), input).unwrap().proposal.id;
    // ...the stored plan does not, nor what another reader is shown.
    let stored = o.store().kv_get(NS_PROPOSALS, &id).unwrap().expect("the stored proposal");
    assert!(!stored.to_string().contains("merger_codename"), "{stored}");
    assert_eq!(
        stored["plan"]["needs_migration"],
        json!([
            "1 vendor entities hold properties that closed vendor does not declare: add drop_values or acknowledge \
             with check undeclared_property"
        ])
    );
    let eve = Principal::member("eve", "default");
    let view = o.get_proposal(&eve, &id).unwrap();
    assert!(!serde_json::to_string(&view).unwrap().contains("merger_codename"), "{view:?}");
    // The admin's own view still names it, in the samples planned for them.
    let view = o.get_proposal(&admin(), &id).unwrap();
    assert!(view.proposal.plan.issue_samples[0].reason.contains("merger_codename"), "{view:?}");
}

/// A restricted vendor holding `salary`, which only its acl (and admins)
/// may read, and a vendor anyone may read.
fn vendors_with_a_secret() -> Ontology {
    let o = world(VENDORS);
    let boss = EntityInput::new("vendor", "boss", "Boss")
        .prop("salary", 250_000)
        .prop("visibility", "restricted")
        .prop("acl", json!(["person:boss"]));
    o.upsert(&ctx(), boss).unwrap();
    o.upsert(&ctx(), EntityInput::new("vendor", "v1", "V1").prop("name", "Acme")).unwrap();
    o
}

/// Does `text` name the secret vendor, or the property only it holds?
fn names_the_secret(text: &str) -> bool {
    text.contains("salary") || text.contains("vendor:boss")
}

/// The text of the stored error of the first proposal `p` lists.
fn listed_error(o: &Ontology, p: &Principal) -> String {
    let listed = o.list_proposals(p, None, 10).unwrap();
    listed[0].proposal.error.clone().unwrap_or_default()
}

#[test]
fn stored_proposals_their_locks_and_their_failures_name_nothing_only_unreadable_objects_hold() {
    let o = vendors_with_a_secret();
    o.schema_lock(&ctx(), "object_types", "vendor", "procurement owns it").unwrap();
    let close = || set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), json!([]))] }));
    let input =
        || ProposalInput { title: "Close vendor".into(), rationale: String::new(), change_set: close(), source: None };
    // The admin who proposes it may read the secret vendor: their own plan
    // names it, in the lock the change breaks and in the change's sample.
    let mine = o.schema_plan(&admin(), &close()).unwrap();
    assert!(mine.locked_violations[0].reason.contains("salary"), "{:?}", mine.locked_violations);
    assert!(mine.changes[0].sample.contains(&"vendor:boss".to_string()), "{:?}", mine.changes);
    let id = o.propose_schema(&ctx(), input()).unwrap().proposal.id;
    // A member who may not read it lists the stored proposal...
    let eve = Principal::member("eve", "default");
    let listed = serde_json::to_string(&o.list_proposals(&eve, None, 10).unwrap()).unwrap();
    assert!(!names_the_secret(&listed), "{listed}");
    assert!(
        listed.contains(
            "a breaking change to the locked definition: 1 vendor entities hold properties that closed vendor does \
             not declare"
        ),
        "{listed}"
    );
    // ...and reads it with the samples planned for them.
    let view = o.get_proposal(&eve, &id).unwrap();
    assert!(!names_the_secret(&serde_json::to_string(&view).unwrap()), "{view:?}");
    assert_eq!(view.proposal.plan.changes[0].sample, ["vendor:v1"]);
    // An approval fails on the lock: the approver is told in their own
    // words, the proposal keeps the refusal as every reader may read it.
    let lead = ActionContext::new(Principal::admin("lead"), "default");
    let e = o.review_proposal(&lead, &id, Decision::Approve, "", None).unwrap_err().to_string();
    assert!(e.contains("locked definitions") && e.contains("salary"), "{e}");
    let error = listed_error(&o, &eve);
    assert!(error.contains("locked definitions") && !names_the_secret(&error), "{error}");
    // Unlocked and revised, an approval fails on the missing migration alike.
    o.schema_unlock(&ctx(), "object_types", "vendor").unwrap();
    o.revise_proposal(&ctx(), &id, input()).unwrap();
    let e = o.review_proposal(&lead, &id, Decision::Approve, "", None).unwrap_err().to_string();
    assert!(e.contains("needs a migration") && e.contains("salary"), "{e}");
    let error = listed_error(&o, &eve);
    assert!(
        error.contains(
            "needs a migration: 1 vendor entities hold properties that closed vendor does not declare: add \
             drop_values or acknowledge with check undeclared_property"
        ) && !names_the_secret(&error),
        "{error}"
    );
    // The audit events of the failures name nothing either.
    let failures =
        o.events(&admin(), &EventFilter { action: Some("schema.proposal.fail".into()), ..Default::default() }).unwrap();
    assert_eq!(failures.len(), 2);
    for f in &failures {
        assert!(!names_the_secret(&f.payload.to_string()), "{}", f.payload);
    }
}

#[test]
fn a_stored_plan_counts_every_holder_of_a_kind_in_its_one_neutral_text() {
    let o = world(VENDORS);
    o.upsert(&ctx(), EntityInput::new("vendor", "v1", "V1").prop("color", "red")).unwrap();
    o.upsert(&ctx(), EntityInput::new("vendor", "v2", "V2").prop("size", 3)).unwrap();
    let close = set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), json!([]))] }));
    // The planner is told one issue per property...
    assert_eq!(o.schema_plan(&admin(), &close).unwrap().needs_migration.len(), 2);
    let input =
        ProposalInput { title: "Close vendor".into(), rationale: String::new(), change_set: close, source: None };
    let id = o.propose_schema(&ctx(), input).unwrap().proposal.id;
    // ...the stored plan one text over both holders...
    let stored = o.store().kv_get(NS_PROPOSALS, &id).unwrap().expect("the stored proposal");
    let neutral = "2 vendor entities hold properties that closed vendor does not declare";
    assert_eq!(
        stored["plan"]["needs_migration"],
        json!([format!("{neutral}: add drop_values or acknowledge with check undeclared_property")])
    );
    assert_eq!(stored["plan"]["changes"][0]["reasons"], json!([neutral]));
    // ...and the audit event counts both breaking effects.
    let created = o
        .events(&admin(), &EventFilter { action: Some("schema.proposal.create".into()), ..Default::default() })
        .unwrap();
    assert_eq!(created[0].payload["needs_migration"], json!(2));
    // A holder the proposer may not read counts toward the same text.
    let o = vendors_with_a_secret();
    o.upsert(&ctx(), EntityInput::new("vendor", "v2", "V2").prop("color", "red")).unwrap();
    let close = set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), json!([]))] }));
    let eve = ActionContext::new(Principal::member("eve", "default"), "default");
    let input =
        ProposalInput { title: "Close vendor".into(), rationale: String::new(), change_set: close, source: None };
    let id = o.propose_schema(&eve, input).unwrap().proposal.id;
    let stored = o.store().kv_get(NS_PROPOSALS, &id).unwrap().expect("the stored proposal");
    assert_eq!(stored["plan"]["changes"][0]["reasons"], json!([neutral]), "{stored}");
}

/// A proposal of `set` titled `title`.
fn proposal(title: &str, set: SchemaChangeSet) -> ProposalInput {
    ProposalInput { title: title.into(), rationale: String::new(), change_set: set, source: None }
}

/// The payloads of the events of `action` that `p` reads.
fn payloads(o: &Ontology, p: &Principal, action: &str) -> Vec<Value> {
    let filter = EventFilter { action: Some(action.into()), ..Default::default() };
    o.events(p, &filter).unwrap().into_iter().map(|e| e.payload).collect()
}

#[test]
fn an_overridden_locks_audit_event_names_nothing_only_unreadable_objects_hold() {
    let neutral = "a breaking change to the locked definition: 1 vendor entities hold properties that closed vendor \
                   does not declare";
    let eve = Principal::member("eve", "default");
    let close = |o: &Ontology| {
        let ack = json!([{ "action": "acknowledge", "check": "undeclared_property" }]);
        set(json!({ "changes": [put_type(o, "vendor", json!({ "closed": true }), ack)], "override_locks": true }))
    };
    // An admin applies it over the lock: their own result names the secret...
    let o = vendors_with_a_secret();
    o.schema_lock(&ctx(), "object_types", "vendor", "procurement owns it").unwrap();
    let applied = o.schema_apply(&ctx(), close(&o)).unwrap();
    assert!(applied.plan.locked_violations[0].reason.contains("salary"), "{:?}", applied.plan.locked_violations);
    // ...the schema.change event every member reads records the override,
    // naming nothing only the secret vendor holds.
    let changes = payloads(&o, &eve, "schema.change");
    let overrides = changes.iter().find(|p| p.get("override_locks").is_some()).expect("the override is recorded");
    assert_eq!(overrides["override_locks"]["violations"][0]["reason"], json!(neutral), "{overrides}");
    assert!(!names_the_secret(&overrides.to_string()), "{overrides}");
    // An approved proposal that overrides the lock (both admins) records it alike.
    let o = vendors_with_a_secret();
    o.schema_lock(&ctx(), "object_types", "vendor", "procurement owns it").unwrap();
    let id = o.propose_schema(&ctx(), proposal("Close vendor", close(&o))).unwrap().proposal.id;
    let lead = ActionContext::new(Principal::admin("lead"), "default");
    o.review_proposal(&lead, &id, Decision::Approve, "", None).unwrap();
    let changes = payloads(&o, &eve, "schema.change");
    let approved = changes.iter().find(|p| p["proposal"] == json!(id)).expect("the approved change");
    assert_eq!(approved["override_locks"]["violations"][0]["reason"], json!(neutral), "{approved}");
    assert!(!names_the_secret(&approved.to_string()), "{approved}");
}

#[test]
fn a_stored_lock_reason_counts_the_holders_of_a_kind_once() {
    let o = vendors_with_a_secret();
    for i in 2..=11 {
        o.upsert(&ctx(), EntityInput::new("vendor", format!("c{i}"), "C").prop("color", "red")).unwrap();
    }
    o.schema_lock(&ctx(), "object_types", "vendor", "procurement owns it").unwrap();
    let close = set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), json!([]))] }));
    let eve = ActionContext::new(Principal::member("eve", "default"), "default");
    // Eve is told of the 10 color holders she may read and of 1 she may not.
    let mine = o.schema_plan(&eve.principal, &close).unwrap();
    assert_eq!(
        mine.changes[0].reasons,
        [
            "10 vendor entities hold color, which closed vendor does not declare",
            "1 vendor entities hold properties that closed vendor does not declare"
        ]
    );
    let id = o.propose_schema(&eve, proposal("Close vendor", close)).unwrap().proposal.id;
    // The stored plan says the kind's 11 holders once, in the lock too: "1
    // vendor ..." ends "11 vendor ...", and no count is spliced.
    let stored = o.store().kv_get(NS_PROPOSALS, &id).unwrap().expect("the stored proposal");
    let neutral = "11 vendor entities hold properties that closed vendor does not declare";
    assert_eq!(stored["plan"]["changes"][0]["reasons"], json!([neutral]), "{stored}");
    assert_eq!(
        stored["plan"]["locked_violations"][0]["reason"],
        json!(format!("a breaking change to the locked definition: {neutral}")),
        "{stored}"
    );
    assert_eq!(
        stored["plan"]["needs_migration"],
        json!([format!("{neutral}: add drop_values or acknowledge with check undeclared_property")])
    );
    let risks = stored["plan"]["risk_reasons"].to_string();
    assert!(risks.contains(&format!("breaking: put_object_type vendor ({neutral})")), "{risks}");
}

#[test]
fn a_stored_plan_counts_only_the_holders_its_migrations_leave_in_each_list() {
    let o = vendors_with_a_secret();
    o.upsert(&ctx(), EntityInput::new("vendor", "v2", "V2").prop("color", "red")).unwrap();
    let close =
        |migrations: Value| set(json!({ "changes": [put_type(&o, "vendor", json!({ "closed": true }), migrations)] }));
    let eve = ActionContext::new(Principal::member("eve", "default"), "default");
    let resolvers = "add drop_values or acknowledge with check undeclared_property";
    let unread = format!("1 vendor entities hold properties that closed vendor does not declare: {resolvers}");
    // drop_values resolves v2's color: what needs a migration is the one
    // holder eve may not read, in her plan and in the stored one.
    let drop_color = json!([{ "action": "drop_values", "property": "color" }]);
    assert_eq!(
        o.schema_plan(&eve.principal, &close(drop_color.clone())).unwrap().needs_migration,
        std::slice::from_ref(&unread)
    );
    let id = o.propose_schema(&eve, proposal("Close vendor", close(drop_color.clone()))).unwrap().proposal.id;
    let stored = o.store().kv_get(NS_PROPOSALS, &id).unwrap().expect("the stored proposal");
    assert_eq!(stored["plan"]["needs_migration"], json!([unread]), "{stored}");
    // The change's reason still counts every holder it breaks.
    let all = "2 vendor entities hold properties that closed vendor does not declare";
    assert_eq!(stored["plan"]["changes"][0]["reasons"], json!([all]), "{stored}");
    // Acknowledged, the warning counts what the acknowledgement keeps.
    let kept = with(drop_color, json!([{ "action": "acknowledge", "check": "undeclared_property" }]));
    let id = o.propose_schema(&eve, proposal("Close vendor, keep the rest", close(kept))).unwrap().proposal.id;
    let stored = o.store().kv_get(NS_PROPOSALS, &id).unwrap().expect("the stored proposal");
    let warnings = stored["plan"]["warnings"].to_string();
    assert!(
        warnings.contains(
            "1 vendor entities keep properties that closed vendor does not declare (acknowledged undeclared_property)"
        ) && !warnings.contains("2 vendor entities keep"),
        "{warnings}"
    );
}

const SECRET_GADGETS: &str = r#"
[object_types.gadget]
properties.color = { type = "string" }
properties.serial = { type = "string" }

[object_types.device]
properties.serial = { type = "string", required = true }
properties.color = { type = "string" }
"#;

#[test]
fn a_failed_approval_stores_no_object_its_plan_errors_name() {
    let o = world(SECRET_GADGETS);
    let secret = EntityInput::new("gadget", "g1", "G1")
        .prop("serial", "s1")
        .prop("visibility", "restricted")
        .prop("acl", json!(["person:boss"]));
    o.upsert(&ctx(), secret).unwrap();
    let retype = || {
        let migrations = json!([{ "action": "retype", "to": "device" }]);
        set(json!({ "changes": [ { "op": "delete_object_type", "name": "gadget", "migrations": migrations } ] }))
    };
    let eve = ActionContext::new(Principal::member("eve", "default"), "default");
    let id = o.propose_schema(&eve, proposal("Gadgets are devices", retype())).unwrap().proposal.id;
    let lead = ActionContext::new(Principal::admin("lead"), "default");
    // The new id is taken by then: the approver is told which ids...
    o.upsert(&ctx(), EntityInput::new("device", "g1", "G1").prop("serial", "s2")).unwrap();
    let e = o.review_proposal(&lead, &id, Decision::Approve, "", None).unwrap_err().to_string();
    assert!(e.contains("cannot retype gadget:g1: device:g1 already exists"), "{e}");
    // ...the proposal and its audit event keep only what failed.
    let error = listed_error(&o, &eve.principal);
    assert_eq!(error, "invalid: schema change rejected: cannot retype an object: its new id already exists");
    // Freed, revised, and then the secret object loses what the move needs:
    // the migration's dry run refuses, and its text stays with the approver.
    o.delete(&ctx(), "device:g1").unwrap();
    o.revise_proposal(&eve, &id, proposal("Gadgets are devices", retype())).unwrap();
    o.patch(&ctx(), EntityPatch { id: "gadget:g1".into(), unset: vec!["serial".into()], ..Default::default() })
        .unwrap();
    let e = o.review_proposal(&lead, &id, Decision::Approve, "", None).unwrap_err().to_string();
    assert!(e.contains("migration does not validate: "), "{e}");
    let error = listed_error(&o, &eve.principal);
    assert_eq!(
        error,
        "invalid: schema change rejected: migration does not validate (its error names stored data, which this \
         record leaves out)"
    );
    for payload in payloads(&o, &admin(), "schema.proposal.fail") {
        let text = payload.to_string();
        assert!(!text.contains("gadget:g1") && !text.contains("device:g1"), "{text}");
    }
}

/// `laptop` extends `asset`; `account` keeps emails apart, and
/// `admin_account` holds emails outside its scope.
const ATTRIBUTED: &str = r#"
[object_types.asset]
properties.tag = { type = "string" }

[object_types.laptop]
extends = "asset"
properties.ram = { type = "int" }

[object_types.account]
unique = [["email"]]
properties.email = { type = "string" }

[object_types.admin_account]
properties.email = { type = "string" }
"#;

#[test]
fn an_issue_goes_with_the_change_that_alters_its_rule_not_the_first_put_in_the_chain() {
    let o = world(ATTRIBUTED);
    o.upsert(&ctx(), EntityInput::new("laptop", "l1", "L1").prop("tag", "t1").prop("color", "grey")).unwrap();
    let ack = |check: &str| json!([{ "action": "acknowledge", "check": check }]);
    // A put that only describes laptop comes first; closing asset is what
    // closes laptop, so its acknowledgement accepts laptop's color.
    let closed = set(json!({ "changes": [
        put_type(&o, "laptop", json!({ "description": "A portable computer." }), json!([])),
        put_type(&o, "asset", json!({ "closed": true }), ack("undeclared_property")) ] }));
    let p = o.schema_plan(&admin(), &closed).unwrap();
    assert!(p.applicable(), "{p:?}");
    assert_eq!(p.issue_samples.iter().map(|s| s.change).collect::<Vec<_>>(), [Some(1)]);
    // A put that only describes account comes first; admin_account starting
    // to extend account is what widens the tuple over its objects.
    o.upsert(&ctx(), EntityInput::new("account", "a", "A").prop("email", "x@test")).unwrap();
    o.upsert(&ctx(), EntityInput::new("admin_account", "root", "Root").prop("email", "x@test")).unwrap();
    let widened = set(json!({ "changes": [
        put_type(&o, "account", json!({ "description": "Someone who signs in." }), json!([])),
        put_type(&o, "admin_account", json!({ "extends": "account" }), ack("unique_conflict")) ] }));
    let p = o.schema_plan(&admin(), &widened).unwrap();
    assert!(p.applicable(), "{p:?}");
    assert_eq!(p.issue_samples.iter().map(|s| s.change).collect::<Vec<_>>(), [Some(1)]);
}

#[test]
fn a_property_deleted_from_a_closed_parent_keeps_its_issue_after_an_earlier_description_put() {
    let o = world(ATTRIBUTED);
    o.upsert(&ctx(), EntityInput::new("laptop", "l1", "L1").prop("tag", "t1")).unwrap();
    let close = put_type(&o, "asset", json!({ "closed": true }), json!([]));
    o.schema_apply(&ctx(), set(json!({ "changes": [close] }))).unwrap();
    // Deleting tag from closed asset leaves laptop's tag undeclared: the
    // delete is what narrows laptop, not the put that describes it, so its
    // acknowledgement accepts the issue. (The values of a removed property
    // are kept by a bare acknowledge, given for the whole set here: that
    // older issue goes with the first change whose scope holds the kind.)
    let keep = json!([{ "action": "acknowledge", "check": "undeclared_property" }]);
    let delete = json!({ "op": "delete_property", "object_type": "asset", "name": "tag", "migrations": keep });
    let described = put_type(&o, "laptop", json!({ "description": "A portable computer." }), json!([]));
    let both = set(json!({ "changes": [described, delete], "migrations": [{ "action": "acknowledge" }] }));
    let p = o.schema_plan(&admin(), &both).unwrap();
    assert!(p.applicable(), "{p:?}");
    let undeclared: Vec<Option<usize>> =
        p.issue_samples.iter().filter(|s| s.check == "undeclared_property").map(|s| s.change).collect();
    assert_eq!(undeclared, [Some(1)], "{:?}", p.issue_samples);
}

#[test]
fn a_renamed_link_types_samples_name_the_relation_its_reason_names() {
    let o = ownership();
    let mut def = serde_json::to_value(&o.schema().link_types["owns"]).unwrap();
    def["properties"] = json!({ "since": { "type": "date" } });
    let renamed = set(json!({ "changes": [
        { "op": "rename_link_type", "from": "owns", "to": "holds" },
        { "op": "put_link_type", "name": "holds", "def": def } ] }));
    let p = o.schema_plan(&admin(), &renamed).unwrap();
    assert_eq!(p.issue_samples.len(), 1, "{:?}", p.issue_samples);
    assert_eq!(p.issue_samples[0].reason, "1 holds links hold properties that link type holds does not accept");
    assert_eq!(p.issue_samples[0].sample, ["person:a -holds-> project:p1"]);
}

#[test]
fn deleting_a_property_warns_of_every_tuple_it_drops() {
    let o = world(PEOPLE);
    let both = put_type(&o, "person", json!({ "unique": [["email"], ["email", "team"]] }), json!([]));
    o.schema_apply(&ctx(), set(json!({ "changes": [both] }))).unwrap();
    let delete = set(json!({ "changes": [ { "op": "delete_property", "object_type": "person", "name": "team" } ] }));
    let p = o.schema_plan(&admin(), &delete).unwrap();
    assert!(p.applicable(), "{p:?}");
    assert!(
        p.warnings.contains(&"delete_property person.team drops unique (email, team) of person".to_string()),
        "{:?}",
        p.warnings
    );
    // (email) still keeps those objects apart: nothing is loosened.
    assert!(p.changes[0].reasons.is_empty(), "{:?}", p.changes[0].reasons);
    o.schema_apply(&ctx(), delete).unwrap();
    assert_eq!(o.schema().object_types["person"].unique, [["email"]]);
}

const CONTACTS: &str = r#"
[object_types.person]
properties.email = { type = "string" }
properties.team = { type = "string" }

[object_types.contact]
properties.email = { type = "string" }
"#;

#[test]
fn a_retype_that_grows_an_acknowledged_group_counts_only_what_moves_in() {
    let o = world(CONTACTS);
    o.apply(
        &ctx(),
        vec![
            Mutation::Upsert(person("a", "x@test")),
            Mutation::Upsert(person("b", "x@test")),
            Mutation::Upsert(EntityInput::new("contact", "c", "C").prop("email", "x@test")),
        ],
    )
    .unwrap();
    let ack = json!([{ "action": "acknowledge", "check": "unique_conflict" }]);
    o.schema_apply(&ctx(), set(json!({ "changes": [put_type(&o, "person", json!({ "unique": [["email"]] }), ack)] })))
        .unwrap();
    let retype = |migrations: Value| {
        let all = with(json!([{ "action": "retype", "to": "person" }]), migrations);
        json!({ "op": "delete_object_type", "name": "contact", "migrations": all })
    };
    let p = plan_of(&o, retype(json!([])));
    assert_eq!(
        p.needs_migration,
        ["1 entities share unique (email) of person in their workspace (1 group; 2 more accepted before): fix the \
          data first, or add acknowledge with check unique_conflict"]
    );
    assert_eq!(
        (p.issue_samples[0].change, p.issue_samples[0].sample.as_slice()),
        (Some(0), ["contact:c".to_string()].as_slice())
    );
    only_its_check_acknowledges(&o, "unique_conflict", "1 entities keep sharing unique (email) of person", retype);
}

const WIDENED: &str = r#"
[object_types.person]
properties.scores = { type = "list", items = "int" }
properties.born = { type = "date" }

[object_types.project]

[link_types.owns]
from = ["person"]
to = ["project"]
properties.since = { type = "date", required = true }
"#;

#[test]
fn widening_an_element_type_a_date_or_a_required_link_property_is_visible() {
    let o = world(WIDENED);
    let scores = json!({ "op": "put_property", "object_type": "person", "name": "scores",
        "def": { "type": "list", "items": "float" } });
    loosens(&o, scores, "widens items of person.scores from int to float");
    let born = json!({ "op": "put_property", "object_type": "person", "name": "born", "def": { "type": "string" } });
    loosens(&o, born, "widens person.born from date to string");
    let optional = put_link(&o, "owns", json!({ "properties": { "since": { "type": "date" } } }), json!([]));
    loosens(&o, optional, "makes link property since of owns optional");
}

mod pg {
    use super::*;
    use crate::common::TestTenant;

    #[test]
    fn an_acknowledged_tuple_binds_new_writes_on_postgres() {
        let Some(pg) = TestTenant::new("typed_evolution_unique") else { return };
        let o = pg.open(Schema::from_toml(PEOPLE).unwrap(), onto_core::OntologyOptions::default());
        o.apply(&ctx(), vec![Mutation::Upsert(person("a", "x@test")), Mutation::Upsert(person("b", "x@test"))])
            .unwrap();
        let unique = |migrations: Value| put_type(&o, "person", json!({ "unique": [["email"]] }), migrations);
        assert!(!plan_of(&o, unique(json!([{ "action": "acknowledge" }]))).applicable());
        let ack = unique(json!([{ "action": "acknowledge", "check": "unique_conflict" }]));
        o.schema_apply(&ctx(), set(json!({ "changes": [ack] }))).unwrap();
        // Another process opens the stored schema and judges by it.
        let other = pg.open(Schema::from_toml(PEOPLE).unwrap(), onto_core::OntologyOptions::default());
        let e = other.upsert(&ctx(), person("c", "x@test")).unwrap_err();
        assert_eq!(e.check(), Some("unique_conflict"), "{e}");
        other.upsert(&ctx(), person("b", "x@test").prop("team", "core")).unwrap();
        assert_eq!(other.get(&admin(), "person:a").unwrap().props["email"], json!("x@test"));
    }
}
