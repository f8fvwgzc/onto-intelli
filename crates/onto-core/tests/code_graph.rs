//! `builtin:code-graph` (docs/design/TYPED.md section 10, docs/CODE_GRAPH.md):
//! the vocabulary local-graph-intelli-engine projects a code index onto. The
//! package is a preview that follows projection 1, layers on enterprise and
//! after the default layers, and adds no lint finding above info (that its
//! names never collide with another package's is checked in `packs.rs`).
//! Its unique tuples are the frozen id recipe's identities, and its observed
//! link types are closed and carry the provenance properties. A fixture
//! export in the contract's order and canonical form applies as engine
//! mutations (in memory and on PostgreSQL, whole or in chunks), the write
//! judge holds the projection to its identity and provenance, the contract
//! document shows lines the engine accepts, and agents see the declarations
//! in a compact rendering.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use onto_core::code_graph::{self, KINDS, PROJECTION};
use onto_core::dsl::{self, Format, RenderOptions};
use onto_core::lint::{self, Severity};
use onto_core::packs;
use onto_core::schema::{PACKAGES, PropType, TYPED_WRITER, builtin_package};
use onto_core::store::MemoryStore;
use onto_core::{
    ActionContext, EntityInput, Error, LinkInput, Mutation, Ontology, OntologyOptions, Principal, Result, Schema,
};

/// The fixture: a small repository's export (two components, an endpoint,
/// a table, a channel and the edges between them, with provenance).
const EXPORT: &str = include_str!("fixtures/code-graph/shop.jsonl");

/// The default layers plus the package, as `[ontology] extend` lists them.
const LAYERS: [&str; 4] = ["enterprise", "data-catalog", "code", "code-graph"];

/// The link types lge observes in code: closed, with provenance.
const OBSERVED: [&str; 7] = [
    "component_depends_on",
    "exposes_api",
    "calls_api",
    "reads_table",
    "writes_table",
    "publishes_to",
    "consumes_from",
];

fn ctx() -> ActionContext {
    ActionContext::new(Principal::admin("ada"), "default")
}

fn schema() -> Schema {
    common::layered(&LAYERS)
}

/// The package's own layer, parsed as plain TOML.
fn raw() -> toml::Table {
    toml::from_str(code_graph::SCHEMA).unwrap()
}

fn names_in(t: &toml::Table, key: &str) -> BTreeSet<String> {
    t.get(key).and_then(|v| v.as_table()).map(|t| t.keys().cloned().collect()).unwrap_or_default()
}

/// The fixture's lines, each parsed as JSON.
fn lines() -> Vec<(String, Value)> {
    EXPORT.lines().map(|l| (l.to_string(), serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}")))).collect()
}

/// The fixture as engine mutations, in file order.
fn mutations() -> Vec<Mutation> {
    EXPORT.lines().map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not a mutation: {l}: {e}"))).collect()
}

/// An ontology with the package, holding the repository the index names
/// (the repository connector of the same name writes it).
fn ontology() -> Ontology {
    let o = Ontology::open(schema(), Arc::new(MemoryStore::default()), OntologyOptions::default()).unwrap();
    o.upsert(&ctx(), EntityInput::new("repository", "shop", "shop")).unwrap();
    o
}

/// An ontology with the fixture applied.
fn loaded() -> Ontology {
    let o = ontology();
    o.apply(&ctx(), mutations()).unwrap();
    o
}

/// The check name of a refusal.
fn check_of<T: std::fmt::Debug>(r: Result<T>) -> String {
    let e = r.expect_err("refused");
    e.check().unwrap_or_else(|| panic!("no check name: {e}")).to_string()
}

/// An observed link from the fixture's billing component to its endpoint,
/// with `props` instead of the exported provenance.
fn calls_api(props: Value) -> Mutation {
    let props: Map<String, Value> = props.as_object().cloned().unwrap();
    Mutation::Link(LinkInput {
        from: "code_component:shop.services/billing".into(),
        rel: "calls_api".into(),
        to: "api_endpoint:shop.GET./v1/orders/{id}%2Ejson".into(),
        props,
    })
}

/// A line in the contract's canonical form: the keys in the documented
/// order (`op` first), the keys of `props` sorted, `props` left out when it
/// is empty, no whitespace, strings as UTF-8.
fn canonical(v: &Value) -> String {
    let order: &[&str] = match v["op"].as_str() {
        Some("upsert") => &["op", "id", "kind", "title", "props"],
        Some("link") => &["op", "from", "rel", "to", "props"],
        other => panic!("op {other:?} is not part of the export"),
    };
    let mut out = Vec::new();
    for key in order {
        let Some(value) = v.get(*key) else { continue };
        if *key == "props" && value.as_object().is_some_and(Map::is_empty) {
            continue;
        }
        let text = match value.as_object() {
            Some(props) => {
                let mut keys: Vec<&String> = props.keys().collect();
                keys.sort();
                let fields: Vec<String> =
                    keys.into_iter().map(|k| format!("{}:{}", serde_json::to_string(k).unwrap(), props[k])).collect();
                format!("{{{}}}", fields.join(","))
            }
            None => value.to_string(),
        };
        out.push(format!("{}:{text}", serde_json::to_string(key).unwrap()));
    }
    format!("{{{}}}", out.join(","))
}

// ── the package ──────────────────────────────────────────────────────────

#[test]
fn the_package_is_a_preview_that_follows_projection_1() {
    assert_eq!(builtin_package("code-graph").unwrap(), code_graph::SCHEMA);
    assert!(PACKAGES.iter().any(|(n, t)| *n == "code-graph" && *t == code_graph::SCHEMA));
    let meta = packs::parse_meta(code_graph::SCHEMA).unwrap();
    assert_eq!(meta.id, "code-graph");
    assert!(meta.preview, "marked preview");
    assert_eq!(meta.projection, Some(PROJECTION));
    assert_eq!(PROJECTION, 1);
    assert_eq!(meta.requires, ["enterprise"]);
    // A plain built-in package, not an industry pack: no marketplace entry.
    assert!(packs::REGISTRY.iter().all(|(id, _, _)| *id != "code-graph"));
    assert!(packs::find("code-graph").is_err());
    // Industry packs keep serializing as before: the new fields stay out.
    let retail = serde_json::to_value(packs::find("retail").unwrap().meta).unwrap();
    assert!(retail.get("preview").is_none() && retail.get("projection").is_none(), "{retail}");
}

#[test]
fn the_package_layers_on_enterprise_alone_and_after_the_default_layers() {
    let alone = Schema::from_toml(code_graph::SCHEMA).unwrap_err();
    assert!(alone.to_string().contains("unknown type"), "it needs enterprise: {alone}");
    for names in [&["enterprise", "code-graph"][..], &LAYERS, &["enterprise", "code-graph", "data-catalog", "code"]] {
        let s = common::layered(names);
        for (kind, _) in KINDS {
            assert!(s.object_types.contains_key(*kind), "{names:?}: {kind}");
        }
        assert!(s.uses_typed_features(), "{names:?}: it raises the writer fence (D8)");
    }
    // Layering it changes nothing the other packages define.
    let before = common::layered(&LAYERS[..3]);
    let after = schema();
    for (name, t) in &before.object_types {
        assert_eq!(
            serde_json::to_value(t).unwrap(),
            serde_json::to_value(&after.object_types[name]).unwrap(),
            "{name}"
        );
    }
    for (name, l) in &before.link_types {
        assert_eq!(serde_json::to_value(l).unwrap(), serde_json::to_value(&after.link_types[name]).unwrap(), "{name}");
    }
}

#[test]
fn the_package_adds_no_lint_finding_above_info() {
    let composed = lint::lint(&schema(), None, &|_| true);
    let base = lint::lint(&common::layered(&LAYERS[..3]), None, &|_| true);
    let above_info = |r: &lint::LintReport| -> BTreeSet<(String, String)> {
        r.findings
            .iter()
            .filter(|f| f.severity != Severity::Info)
            .map(|f| (f.check.clone(), f.target.clone()))
            .collect()
    };
    let new: Vec<_> = above_info(&composed).difference(&above_info(&base)).cloned().collect();
    assert!(new.is_empty(), "{new:#?}");
    assert_eq!(composed.counts.error, 0);
}

#[test]
fn unique_tuples_are_the_identities_of_the_frozen_id_recipe() {
    let s = schema();
    let declared = names_in(&raw(), "object_types");
    let projected: BTreeSet<String> = KINDS.iter().map(|(k, _)| k.to_string()).collect();
    assert_eq!(declared, projected, "the package declares exactly the projected kinds");
    for (kind, identity) in KINDS {
        let t = &s.object_types[*kind];
        let want: Vec<String> = identity.iter().map(|p| p.to_string()).collect();
        assert_eq!(t.unique, vec![want], "{kind}");
        assert!(!t.instruction.is_empty() && !t.description.is_empty(), "{kind}");
        for member in *identity {
            let def = &t.properties[*member];
            assert!(def.required && def.ty == PropType::String, "{kind}.{member}");
        }
        assert_eq!(t.properties["source"].pattern.as_deref(), Some("^[a-z0-9_-]{1,40}$"), "{kind}");
    }
    let index = &s.object_types["code_index"];
    let props: Vec<&str> = index.properties.keys().map(String::as_str).collect();
    assert_eq!(props, ["commit", "dirty", "projection", "service_depth", "source"]);
    assert!(index.properties["projection"].required && index.properties["projection"].ty == PropType::Int);
}

#[test]
fn source_and_table_name_patterns_hold_on_write() {
    let o = ontology();
    let bad_source =
        EntityInput::new("code_index", "Shop", "Shop").prop("source", "Shop").prop("projection", PROJECTION);
    assert!(o.upsert(&ctx(), bad_source).unwrap_err().to_string().contains("code_index.source"));
    let upper = EntityInput {
        id: Some("code_table:shop.Orders".into()),
        kind: "code_table".into(),
        props: json!({ "source": "shop", "name": "Orders" }).as_object().cloned().unwrap(),
        ..Default::default()
    };
    assert!(o.upsert(&ctx(), upper).unwrap_err().to_string().contains("code_table.name"));
    let late = EntityInput::new("code_index", "shop", "shop").prop("source", "shop").prop("projection", 0);
    assert_eq!(check_of(o.upsert(&ctx(), late)), "bad_value", "projection starts at 1");
}

#[test]
fn observed_link_types_are_closed_and_carry_the_provenance_properties() {
    let s = schema();
    for rel in OBSERVED {
        let lt = &s.link_types[rel];
        assert!(lt.closed, "{rel}");
        let props: Vec<&str> = lt.properties.keys().map(String::as_str).collect();
        assert_eq!(props, ["confidence", "end_line", "evidence_file", "method", "start_line"], "{rel}");
        let confidence = &lt.properties["confidence"];
        assert!(confidence.required && confidence.ty == PropType::Float, "{rel}");
        assert_eq!((confidence.min, confidence.max), (Some(0.0), Some(1.0)), "{rel}");
        let method = &lt.properties["method"];
        assert!(method.required && method.ty == PropType::Enum, "{rel}");
        assert_eq!(method.values, ["static", "inferred"], "{rel}");
        assert_eq!(lt.properties["evidence_file"].ty, PropType::String, "{rel}");
        for line in ["start_line", "end_line"] {
            let def = &lt.properties[line];
            assert!(!def.required && def.ty == PropType::Int && def.min == Some(1.0) && def.max.is_none(), "{rel}");
        }
        assert!(!lt.instruction.is_empty(), "{rel}");
    }
    let rels = names_in(&raw(), "link_types");
    assert_eq!(rels.len(), 10, "{rels:?}");
    for rel in &rels {
        let lt = &s.link_types[rel];
        // Exports arrive in chunks: no link type declares a minimum.
        assert!(lt.card.is_none_or(|c| c.min == 0) && lt.inverse_card.is_none_or(|c| c.min == 0), "{rel}");
        assert!(lt.inverse.is_some() && !lt.description.is_empty(), "{rel}");
    }
    // Code cycles stay out of work-item reports.
    assert!(!s.link_types["component_depends_on"].dependency);
    assert_eq!(s.link_types["component_depends_on"].inverse.as_deref(), Some("component_required_by"));
    // People and deployment connectors write runs_as, with what they know.
    assert!(!s.link_types["runs_as"].closed && s.link_types["runs_as"].properties.is_empty());
    assert_eq!(s.link_types["runs_as"].to, ["service"]);
    assert_eq!(s.link_types["indexes_repository"].to, ["repository"]);
    assert_eq!(s.link_types["in_code_index"].from, ["code_component", "api_endpoint", "code_table", "message_channel"]);
}

// ── the export ───────────────────────────────────────────────────────────

#[test]
fn the_fixture_export_is_in_the_contract_order_and_canonical_form() {
    let lines = lines();
    for (text, v) in &lines {
        assert_eq!(*text, canonical(v), "not in canonical form");
    }
    // The form is strict: empty props, unsorted props, a key out of order
    // or whitespace never reproduce themselves.
    for bad in [
        r#"{"op":"link","from":"code_table:shop.orders","rel":"in_code_index","to":"code_index:shop","props":{}}"#,
        r#"{"op":"upsert","id":"code_index:shop","kind":"code_index","title":"shop","props":{"source":"shop","projection":1}}"#,
        r#"{"op":"upsert","kind":"code_index","id":"code_index:shop","title":"shop","props":{"projection":1,"source":"shop"}}"#,
        r#"{"op": "link","from":"code_table:shop.orders","rel":"in_code_index","to":"code_index:shop"}"#,
    ] {
        let v: Value = serde_json::from_str(bad).unwrap();
        assert_ne!(canonical(&v), bad, "taken as canonical: {bad}");
    }
    let (first, rest) = lines.split_first().unwrap();
    assert_eq!((first.1["op"].as_str(), first.1["kind"].as_str()), (Some("upsert"), Some("code_index")));
    let split = rest.iter().position(|(_, v)| v["op"] == "link").unwrap();
    let (upserts, links) = rest.split_at(split);
    assert!(upserts.iter().all(|(_, v)| v["op"] == "upsert" && v["kind"] != "code_index" && v.get("links").is_none()));
    assert!(links.iter().all(|(_, v)| v["op"] == "link"), "upserts, then links");
    let by_kind: Vec<(String, String)> =
        upserts.iter().map(|(_, v)| (v["kind"].as_str().unwrap().into(), v["id"].as_str().unwrap().into())).collect();
    assert!(by_kind.is_sorted(), "object upserts sorted by kind, then id");
    let by_edge: Vec<[String; 3]> =
        links.iter().map(|(_, v)| ["from", "rel", "to"].map(|k| v[k].as_str().unwrap().to_string())).collect();
    assert!(by_edge.is_sorted(), "links sorted by from, rel, to");
    // Every id is the frozen recipe applied to the object's identity.
    for (_, v) in lines.iter().filter(|(_, v)| v["op"] == "upsert") {
        let kind = v["kind"].as_str().unwrap();
        let identity = code_graph::identity(kind).unwrap();
        let parts: Vec<&str> = identity.iter().map(|p| v["props"][*p].as_str().unwrap()).collect();
        assert_eq!(v["id"].as_str().unwrap(), code_graph::id(kind, &parts).unwrap(), "{v}");
    }
    assert_eq!(first.1["props"]["projection"], json!(PROJECTION));
    // Every line is an engine mutation.
    let muts = mutations();
    assert_eq!(muts.len(), 19);
    assert_eq!(muts.iter().filter(|m| matches!(m, Mutation::Upsert(_))).count(), 6);
    assert_eq!(muts.iter().filter(|m| matches!(m, Mutation::Link(_))).count(), 13);
}

/// What applying the fixture leaves: the six projected objects (beside the
/// repository) and the thirteen links, provenance included.
fn assert_projected(o: &Ontology) {
    o.read(|g, _| {
        let kinds: Vec<&str> = g.entities().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds.len(), 7, "{kinds:?}");
        assert_eq!(g.links().count(), 13);
        let calls = g.links().find(|l| l.rel == "calls_api").expect("calls_api");
        assert_eq!(calls.props["confidence"], json!(0.8));
        assert_eq!(calls.props["method"], json!("inferred"));
        assert_eq!(calls.props["start_line"], json!(12));
        let index = g.get("code_index:shop").expect("the index");
        assert_eq!(index.props["projection"], json!(1));
        assert_eq!(g.links().filter(|l| l.rel == "in_code_index").count(), 5, "every projected object");
        assert!(g.get("message_channel:shop.order%2Ecreated").is_some());
    });
}

#[test]
fn the_fixture_export_applies_to_an_engine_composed_with_the_package() {
    let o = loaded();
    assert_projected(&o);
    assert_eq!(o.store().min_writer().unwrap(), TYPED_WRITER, "the package raises the writer fence (D8)");
    // Applying the same export again changes nothing.
    let again = o.apply(&ctx(), mutations()).unwrap();
    assert_eq!(again.links, 0);
    assert_projected(&o);
}

#[test]
fn the_fixture_export_applies_in_chunks_because_no_link_type_has_a_minimum() {
    let o = ontology();
    for chunk in mutations().chunks(4) {
        o.apply(&ctx(), chunk.to_vec()).unwrap();
    }
    assert_projected(&o);
}

/// An upsert of a projected object under `id`, holding `parts` as its
/// identity properties.
fn projected(kind: &str, id: String, parts: &[&str]) -> Mutation {
    let names = code_graph::identity(kind).unwrap();
    let props: Map<String, Value> = names.iter().zip(parts).map(|(n, p)| (n.to_string(), json!(p))).collect();
    Mutation::Upsert(EntityInput { id: Some(id), kind: kind.into(), props, ..Default::default() })
}

#[test]
fn every_id_the_recipe_returns_is_one_the_engine_accepts() {
    let o = ontology();
    let prefix = "api_endpoint:shop.GET.".len();
    let longest = "a".repeat(code_graph::MAX_ID_BYTES - prefix);
    let accepted: [(&str, Vec<&str>); 7] = [
        ("code_component", vec!["shop", "."]),
        ("code_component", vec!["shop", ":lib"]),
        ("api_endpoint", vec!["shop", "POST", "/v1/jobs/{id}:run"]),
        ("api_endpoint", vec!["shop", "GET", "/v1/rates/{from}>{to}.json"]),
        ("api_endpoint", vec!["shop", "GET", &longest]),
        ("code_table", vec!["shop", "größe"]),
        ("message_channel", vec!["shop", "jobs\r\n"]),
    ];
    for (kind, parts) in accepted {
        let id = code_graph::id(kind, &parts).unwrap();
        o.apply(&ctx(), vec![projected(kind, id.clone(), &parts)]).unwrap_or_else(|e| panic!("{id}: {e}"));
    }
    // What the recipe refuses, the engine refuses too: the exporter skips
    // and reports the object instead of losing the chunk that holds it.
    let over = "a".repeat(code_graph::MAX_ID_BYTES - prefix + 1);
    let refused: [(&str, Vec<&str>); 3] = [
        ("message_channel", vec!["shop", "events:"]),
        ("api_endpoint", vec!["shop", "GET", "/v1/jobs/{id}:"]),
        ("api_endpoint", vec!["shop", "GET", &over]),
    ];
    for (kind, parts) in refused {
        assert!(code_graph::id(kind, &parts).is_err(), "{kind} {parts:?}");
        let joined: Vec<String> = parts.iter().map(|p| code_graph::escape_part(p)).collect();
        let raw = format!("{kind}:{}", joined.join("."));
        let e = o.apply(&ctx(), vec![projected(kind, raw.clone(), &parts)]).unwrap_err();
        assert_eq!(e.to_string(), format!("invalid: invalid id '{raw}'"));
    }
}

#[test]
fn a_reexport_without_a_commit_sends_null_and_removes_the_previous_commit() {
    let o = loaded();
    o.read(|g, _| assert!(g.get("code_index:shop").expect("the index").props.contains_key("commit")));
    let line = r#"{"op":"upsert","id":"code_index:shop","kind":"code_index","title":"shop","props":{"commit":null,"dirty":false,"projection":1,"service_depth":2,"source":"shop"}}"#;
    let reexport: Mutation = serde_json::from_str(line).unwrap();
    o.apply(&ctx(), vec![reexport.clone()]).unwrap();
    o.read(|g, _| {
        let index = g.get("code_index:shop").expect("the index");
        assert!(index.props.get("commit").is_none(), "{:?}", index.props);
        assert_eq!(index.props["dirty"], json!(false));
    });
    // On a store that has never held the index, the null is no property.
    let fresh = ontology();
    fresh.apply(&ctx(), vec![reexport]).unwrap();
    fresh.read(|g, _| assert!(g.get("code_index:shop").expect("the index").props.get("commit").is_none()));
}

#[test]
fn the_fixture_export_needs_the_repository_its_index_names() {
    let o = Ontology::open(schema(), Arc::new(MemoryStore::default()), OntologyOptions::default()).unwrap();
    let e = o.apply(&ctx(), mutations()).unwrap_err();
    assert!(matches!(&e, Error::NotFound(m) if m.contains("repository:shop")), "{e:?}");
}

#[test]
fn a_second_component_with_the_same_source_and_path_is_refused() {
    let o = loaded();
    let copy = EntityInput {
        id: Some("code_component:shop.services/orders-copy".into()),
        kind: "code_component".into(),
        title: Some("orders copy".into()),
        props: json!({ "source": "shop", "path": "services/orders" }).as_object().cloned().unwrap(),
        ..Default::default()
    };
    assert_eq!(check_of(o.apply(&ctx(), vec![Mutation::Upsert(copy)])), "unique_conflict");
    // Another index may hold the same path.
    let other = EntityInput {
        id: Some(code_graph::id("code_component", &["shop-v2", "services/orders"]).unwrap()),
        kind: "code_component".into(),
        props: json!({ "source": "shop-v2", "path": "services/orders" }).as_object().cloned().unwrap(),
        ..Default::default()
    };
    o.apply(&ctx(), vec![Mutation::Upsert(other)]).unwrap();
}

#[test]
fn an_observed_link_without_confidence_is_refused() {
    let o = loaded();
    let e = o.apply(&ctx(), vec![calls_api(json!({ "method": "static" }))]);
    assert_eq!(check_of(e), "required_missing");
    let e = o.apply(&ctx(), vec![calls_api(json!({ "confidence": 0.5 }))]);
    assert_eq!(check_of(e), "required_missing", "method is required too");
}

#[test]
fn an_unresolved_method_is_refused() {
    let o = loaded();
    let e = o.apply(&ctx(), vec![calls_api(json!({ "confidence": 0.5, "method": "unresolved" }))]).unwrap_err();
    assert_eq!(e.check(), Some("bad_value"), "{e}");
    for bad in [
        json!({ "confidence": 1.5, "method": "static" }),
        json!({ "confidence": 0.5, "method": "static", "start_line": 0 }),
    ] {
        assert_eq!(check_of(o.apply(&ctx(), vec![calls_api(bad.clone())])), "bad_value", "{bad}");
    }
}

#[test]
fn an_undeclared_link_property_is_refused() {
    let o = loaded();
    let e = o.apply(&ctx(), vec![calls_api(json!({ "confidence": 0.5, "method": "static", "commit": "4f2c9a1" }))]);
    assert_eq!(check_of(e), "undeclared_property", "the commit is on code_index");
    // The structural links carry no properties at all.
    let tagged = Mutation::Link(LinkInput {
        from: "code_table:shop.orders".into(),
        rel: "in_code_index".into(),
        to: "code_index:shop".into(),
        props: json!({ "confidence": 1.0 }).as_object().cloned().unwrap(),
    });
    assert_eq!(check_of(o.apply(&ctx(), vec![tagged])), "undeclared_property");
}

// ── the contract document and agents ─────────────────────────────────────

/// docs/CODE_GRAPH.md, read from the source tree.
fn contract() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/CODE_GRAPH.md");
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn the_contract_document_shows_lines_the_engine_accepts() {
    let doc = contract();
    let shown: Vec<&str> = doc.lines().filter(|l| l.starts_with("{\"op\":")).collect();
    assert!(shown.len() >= 2, "an upsert line and a link line");
    for line in &shown {
        let m: Mutation = serde_json::from_str(line).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert!(matches!(m, Mutation::Upsert(_) | Mutation::Link(_)), "{line}");
        assert!(EXPORT.lines().any(|l| l == *line), "the document's line is a line of the fixture: {line}");
    }
    assert!(shown.iter().any(|l| l.starts_with("{\"op\":\"upsert\"")));
    assert!(shown.iter().any(|l| l.starts_with("{\"op\":\"link\"")));
    // The vocabulary table names every type, link type and inverse.
    let t = raw();
    for (rel, def) in t["link_types"].as_table().unwrap() {
        assert!(doc.contains(&format!("`{rel}`")), "{rel}");
        let inverse = def["inverse"].as_str().unwrap();
        assert!(doc.contains(&format!("`{inverse}`")), "{inverse}");
    }
    for kind in names_in(&t, "object_types") {
        assert!(doc.contains(&format!("`{kind}`")), "{kind}");
    }
    // Every pattern the package declares is stated in the document as it is
    // written: an exporter that follows the document is refused by none.
    for (kind, def) in t["object_types"].as_table().unwrap() {
        for (prop, p) in def["properties"].as_table().unwrap() {
            if let Some(pattern) = p.get("pattern").and_then(|v| v.as_str()) {
                assert!(doc.contains(&format!("`{pattern}`")), "{kind}.{prop}: {pattern}");
            }
        }
    }
    // The route is lge's normalized one, and the document says so.
    assert!(doc.contains("as lge normalizes it") && !doc.contains("as the router declares it"));
    // Every golden id the document gives is what the recipe computes.
    for (kind, parts, want) in [
        ("code_component", &["shop", "."][..], "code_component:shop.%2E"),
        ("api_endpoint", &["shop", "GET", "/v1/orders/{}"][..], "api_endpoint:shop.GET./v1/orders/{}"),
        (
            "api_endpoint",
            &["shop", "GET", "/v1/rates/{from}>{to}.json"][..],
            "api_endpoint:shop.GET./v1/rates/{from}%3E{to}%2Ejson",
        ),
        ("message_channel", &["shop", "commandes.reçues"][..], "message_channel:shop.commandes%2Ereçues"),
    ] {
        assert_eq!(code_graph::id(kind, parts).unwrap(), want);
        assert!(doc.contains(want), "{want}");
    }
}

#[test]
fn the_contract_python_reference_refuses_what_the_rust_reference_refuses() {
    let doc = contract();
    let python = doc
        .split("```python\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("a Python block in the contract");
    // Its source pattern is the schema's, anchored by `fullmatch`.
    let t = raw();
    let schema_pattern = t["object_types"]["code_index"]["properties"]["source"]["pattern"].as_str().unwrap();
    let shown = python
        .lines()
        .find_map(|l| l.strip_prefix("SOURCE = re.compile(r\"").and_then(|r| r.strip_suffix("\")")))
        .expect("the source pattern in the Python reference");
    assert_eq!(format!("^{shown}$"), schema_pattern);
    // Every value the Rust reference refuses as data, the Python reference
    // refuses too: (kind, identity values, the Python guard for them).
    let over = "a".repeat(code_graph::MAX_ID_BYTES);
    let refused: [(&str, Vec<&str>, &str); 6] = [
        ("code_component", vec!["shop", ""], "\"\" in parts"),
        ("message_channel", vec!["", "jobs"], "\"\" in parts"),
        ("code_component", vec!["Shop", "lib"], "not SOURCE.fullmatch(parts[0])"),
        ("code_table", vec!["shop.eu", "orders"], "not SOURCE.fullmatch(parts[0])"),
        ("message_channel", vec!["shop", "events:"], "oid.endswith(\":\")"),
        ("api_endpoint", vec!["shop", "GET", &over], "len(oid.encode(\"utf-8\")) > 256"),
    ];
    for (kind, parts, guard) in refused {
        assert!(code_graph::id(kind, &parts).is_err(), "{kind} {parts:?}");
        assert!(python.contains(guard), "the Python reference lacks {guard:?} for {kind} {parts:?}:\n{python}");
    }
    assert!(python.matches("return None  # skip and report").count() >= 2, "{python}");
}

#[test]
fn agents_see_the_code_graph_declarations_in_a_compact_rendering() {
    let options = RenderOptions { format: Format::Compact, kinds: vec!["code_component".into()], max_bytes: None };
    let r = dsl::render(&schema(), &options).unwrap();
    let text = &r.text;
    assert!(text.starts_with("// onto render: compact kinds=code_component\n"), "{text}");
    assert_eq!(r.kinds, ["code_component"]);
    for rel in OBSERVED.iter().chain(&["runs_as", "in_code_index"]) {
        assert!(r.link_types.iter().any(|l| l == rel), "{rel}: {:?}", r.link_types);
    }
    for want in [
        "type code_component",
        "@unique(source, path)",
        "@instruction(\"Written by the lge export, never by hand.",
        "link component_depends_on: code_component -> code_component",
        "@inverse(component_required_by)",
        "confidence: float! @range(0..1)",
        "method: enum(static, inferred)!",
        "start_line: int @range(1..)",
        "link runs_as: code_component -> service",
        "link in_code_index: code_component | api_endpoint | code_table | message_channel -> code_index",
        "@closed",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    let also = text.lines().find(|l| l.starts_with("// also referenced:")).expect("far ends in a comment");
    for far in ["api_endpoint", "code_table", "message_channel", "service", "code_index"] {
        assert!(also.contains(far), "{far}: {also}");
    }
    // Far ends are named, never declared; compact drops presentation.
    assert!(!text.contains("type api_endpoint") && !text.contains("type service"), "{text}");
    assert!(!text.contains("@color") && !text.contains("@weight") && !text.contains("@label"), "{text}");
}

// ── PostgreSQL ───────────────────────────────────────────────────────────

mod pg {
    use super::*;
    use common::TestTenant;

    #[test]
    fn the_fixture_export_applies_on_postgresql() {
        let Some(pg) = TestTenant::new("code_graph") else { return };
        let o = pg.open(schema(), OntologyOptions::default());
        o.upsert(&ctx(), EntityInput::new("repository", "shop", "shop")).unwrap();
        for chunk in mutations().chunks(500) {
            o.apply(&ctx(), chunk.to_vec()).unwrap();
        }
        assert_projected(&o);
        assert_eq!(o.store().min_writer().unwrap(), TYPED_WRITER);
        // Another process reads the projection back, provenance included,
        // and judges against it.
        let other = pg.open(schema(), OntologyOptions::default());
        assert_projected(&other);
        let e = other.apply(&ctx(), vec![calls_api(json!({ "confidence": 0.5, "method": "unresolved" }))]);
        assert_eq!(check_of(e), "bad_value");
    }
}
