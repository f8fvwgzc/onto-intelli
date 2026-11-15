//! `schema.render` and the `render_schema` MCP tool (docs/design/TYPED.md
//! sections 8.4 and 9): the active schema's typed core in the schema
//! language, a read for every reader, bounded to 32 KiB unless the call asks
//! for another bound, and over MCP the rendering itself as the text content.
//! Also: the schema examples in the user guide (docs/TYPED.md) compile.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};

use onto_intelli::actions::{ACTIONS, RENDER_DEFAULT_MAX_BYTES, RENDER_MAX_BYTES};
use onto_intelli::core::Schema;
use onto_intelli::core::dsl::{self, Format, RenderOptions};
use onto_intelli::mcp::McpServer;
use onto_intelli::{Config, Error, Intelli, Principal, Role, seed};

async fn demo() -> Arc<Intelli> {
    let mut cfg = Config::in_memory();
    cfg.engine.default_workspace = "acme".into();
    let intelli = Intelli::open(cfg).await.unwrap();
    seed::load_demo(&intelli, "acme").await.unwrap();
    intelli
}

fn agent() -> Principal {
    Principal::new("bot", vec![Role::Agent], vec!["*".into()])
}

fn admin() -> Principal {
    Principal::admin("lead")
}

/// The library's rendering of the active schema under `options`, as the
/// action returns it.
fn library(i: &Intelli, options: RenderOptions) -> Value {
    serde_json::to_value(dsl::render(&i.ontology().schema(), &options).unwrap()).unwrap()
}

async fn mcp_call(mcp: &McpServer, name: &str, arguments: Value) -> Value {
    mcp.handle(json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": name, "arguments": arguments } }))
        .await
        .unwrap()
}

/// Grow the schema past the default bound: 48 object types with a
/// 1,000-character description each.
async fn grow_schema(i: &Intelli) {
    let changes: Vec<Value> = (0..48)
        .map(|n| {
            json!({ "op": "put_object_type", "name": format!("bulk_{n:02}"), "def": { "description": "x".repeat(1000) } })
        })
        .collect();
    i.call(&admin(), "schema.apply", json!({ "changes": changes, "message": "bulk" })).await.unwrap();
}

/// What `onto schema render` does: fetch the document with `schema.get`
/// as `p` and render it on the client, with the library's defaults (no
/// byte limit), so the caller compares it with an action call that names
/// the same bound.
async fn rendered_from_schema_get(i: &Intelli, p: &Principal, options: &RenderOptions) -> Value {
    let mut doc = i.call(p, "schema.get", json!({})).await.unwrap();
    doc.as_object_mut().unwrap().remove("schema_version");
    let schema = Schema::from_json(doc).unwrap();
    serde_json::to_value(dsl::render(&schema, options).unwrap()).unwrap()
}

#[tokio::test]
async fn schema_render_is_a_read_open_to_every_principal_schema_get_serves() {
    let i = demo().await;
    let listed = ACTIONS.iter().find(|a| a.name == "schema.render").expect("schema.render is listed");
    assert!(!listed.write, "a read action");
    let viewer = Principal::viewer("v", "acme");
    // A principal with no role: schema.get serves it the whole document, so
    // schema.render (and the CLI, which renders schema.get's document) serve
    // it too, and every surface agrees on who may render.
    let nobody = Principal::named("user:n", &[], &["acme"]).unwrap();
    let options = RenderOptions { max_bytes: Some(RENDER_DEFAULT_MAX_BYTES), ..Default::default() };
    for p in [agent(), viewer, admin(), nobody] {
        assert!(i.call(&p, "schema.get", json!({})).await.is_ok(), "{} reads the document", p.id);
        let r = i.call(&p, "schema.render", json!({})).await.unwrap();
        assert!(r["text"].as_str().unwrap().contains("type issue"), "{} reads it: {r}", p.id);
        assert_eq!(r, rendered_from_schema_get(&i, &p, &options).await, "{}: the CLI path gives the same", p.id);
        assert!(i.admit(&p, "schema.render", &json!({})).is_ok());

        let mcp = McpServer::new(i.clone(), p.clone(), false).with_profile("retrieval").unwrap();
        for tool in ["get_schema", "render_schema"] {
            let out = mcp_call(&mcp, tool, json!({})).await;
            assert_eq!(out["result"]["isError"], false, "{} calls {tool}: {out}", p.id);
        }
    }
}

#[tokio::test]
async fn schema_render_returns_the_library_rendering_bounded_to_32_kib_by_default() {
    let i = demo().await;
    let small = i.call(&admin(), "schema.render", json!({})).await.unwrap();
    let mut expected = RenderOptions { max_bytes: Some(RENDER_DEFAULT_MAX_BYTES), ..RenderOptions::default() };
    assert_eq!(small, library(&i, expected.clone()), "the active schema, rendered by dsl::render");
    assert_eq!(small["truncated"], false, "the demo schema fits: {}", small["omitted"]);

    grow_schema(&i).await;
    let full = dsl::render(&i.ontology().schema(), &RenderOptions::default()).unwrap();
    assert!(full.text.len() > RENDER_DEFAULT_MAX_BYTES, "the grown schema is {} bytes", full.text.len());
    let r = i.call(&admin(), "schema.render", json!({ "format": "full", "max_bytes": null })).await.unwrap();
    assert_eq!(r, library(&i, expected.clone()));
    let text = r["text"].as_str().unwrap();
    assert!(text.len() <= RENDER_DEFAULT_MAX_BYTES, "{} bytes", text.len());
    assert!(full.text.starts_with(text), "a bounded rendering is a prefix of the whole one");
    assert_eq!(r["truncated"], true);
    let omitted = r["omitted"].as_array().unwrap();
    assert!(omitted.contains(&json!("type bulk_47")), "{omitted:?}");

    // The largest bound the action takes holds the whole rendering.
    let all = i.call(&admin(), "schema.render", json!({ "max_bytes": RENDER_MAX_BYTES })).await.unwrap();
    assert_eq!(all["text"], full.text.as_str());
    assert_eq!((all["truncated"].clone(), all["omitted"].clone()), (json!(false), json!([])));

    // A small bound stops at a declaration boundary too.
    let cut = i.call(&admin(), "schema.render", json!({ "max_bytes": 300 })).await.unwrap();
    expected.max_bytes = Some(300);
    assert_eq!(cut, library(&i, expected));
    assert!(cut["text"].as_str().unwrap().len() <= 300, "{cut}");
    assert_eq!(cut["truncated"], true);
}

#[tokio::test]
async fn schema_render_focuses_on_kinds_in_compact_form() {
    let i = demo().await;
    let r = i.call(&agent(), "schema.render", json!({ "format": "compact", "kinds": ["issue"] })).await.unwrap();
    let options = RenderOptions {
        format: Format::Compact,
        kinds: vec!["issue".into()],
        max_bytes: Some(RENDER_DEFAULT_MAX_BYTES),
    };
    assert_eq!(r, library(&i, options));
    let text = r["text"].as_str().unwrap();
    assert!(text.starts_with("// onto render: compact kinds=issue\n"), "marked as not editable: {text}");
    assert!(r["kinds"].as_array().unwrap().contains(&json!("issue")), "{r}");
    assert!(!r["link_types"].as_array().unwrap().is_empty(), "the links that touch issue: {r}");
    let whole = i.call(&agent(), "schema.render", json!({})).await.unwrap();
    assert!(text.len() < whole["text"].as_str().unwrap().len(), "focused and compact is smaller");
    // One kind may be given as a string, as other actions take kinds.
    let one = i.call(&agent(), "schema.render", json!({ "format": "compact", "kinds": "issue" })).await.unwrap();
    assert_eq!(one, r);
}

#[tokio::test]
async fn schema_render_refuses_bounds_out_of_range_unknown_formats_and_unknown_kinds() {
    let i = demo().await;
    for bound in [json!(0), json!(RENDER_MAX_BYTES + 1)] {
        let err = i.call(&admin(), "schema.render", json!({ "max_bytes": bound })).await.unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err}");
        assert!(err.to_string().contains("max_bytes must be between 1 and 1048576"), "{err}");
    }
    let err = i.call(&admin(), "schema.render", json!({ "max_bytes": -5 })).await.unwrap_err();
    assert!(matches!(err, Error::Invalid(ref m) if m.starts_with("schema.render:")), "{err}");
    let err = i.call(&admin(), "schema.render", json!({ "format": "terse" })).await.unwrap_err();
    assert!(matches!(err, Error::Invalid(ref m) if m.starts_with("schema.render:")), "{err}");
    let err = i.call(&admin(), "schema.render", json!({ "kinds": ["issue", "nope"] })).await.unwrap_err();
    assert!(err.to_string().contains("unknown kind nope"), "{err}");
}

#[tokio::test]
async fn render_schema_returns_the_rendering_as_text_and_only_its_outline_as_structured_content() {
    let i = demo().await;
    let mcp = McpServer::new(i.clone(), agent(), false).with_profile("retrieval").unwrap();
    let args = json!({ "format": "compact", "kinds": ["issue"] });
    let r = mcp_call(&mcp, "render_schema", args.clone()).await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    let action = i.call(&agent(), "schema.render", args).await.unwrap();
    let content = r["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1, "{r}");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], action["text"], "the rendering, verbatim");
    let structured = r["result"]["structuredContent"].as_object().unwrap();
    let keys: BTreeSet<&str> = structured.keys().map(String::as_str).collect();
    assert_eq!(keys, BTreeSet::from(["kinds", "link_types", "truncated", "omitted"]));
    for key in keys {
        assert_eq!(structured[key], action[key], "{key}");
    }
    assert!(!Value::Object(structured.clone()).to_string().contains("onto render"), "no rendering in it");

    // The default bound holds over MCP too.
    grow_schema(&i).await;
    let r = mcp_call(&mcp, "render_schema", json!({})).await;
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().len() <= RENDER_DEFAULT_MAX_BYTES, "{r}");
    assert_eq!(r["result"]["structuredContent"]["truncated"], true, "{r}");

    let bad = mcp_call(&mcp, "render_schema", json!({ "kinds": ["nope"] })).await;
    assert_eq!(bad["result"]["isError"], true, "{bad}");
    assert!(bad["result"]["content"][0]["text"].as_str().unwrap().contains("unknown kind nope"), "{bad}");
}

#[tokio::test]
async fn schema_render_reads_null_as_an_option_left_out() {
    let i = demo().await;
    let given = json!({ "format": null, "kinds": null, "max_bytes": null });
    let r = i.call(&agent(), "schema.render", given.clone()).await.unwrap();
    assert_eq!(r, i.call(&agent(), "schema.render", json!({})).await.unwrap());
    assert_eq!(r, library(&i, RenderOptions { max_bytes: Some(RENDER_DEFAULT_MAX_BYTES), ..RenderOptions::default() }));

    let mcp = McpServer::new(i.clone(), agent(), false).with_profile("reasoning").unwrap();
    let over_mcp = mcp_call(&mcp, "render_schema", given).await;
    assert_eq!(over_mcp["result"]["isError"], false, "{over_mcp}");
    assert_eq!(over_mcp["result"]["content"][0]["text"], r["text"]);
}

#[tokio::test]
async fn the_render_schema_tool_declares_the_bounds_the_action_takes() {
    let i = demo().await;
    let mcp = McpServer::new(i, agent(), false).with_profile("authoring").unwrap();
    let list = mcp.handle(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await.unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    let tool = tools.iter().find(|t| t["name"] == "render_schema").expect("render_schema is listed");
    let props = &tool["inputSchema"]["properties"];
    assert_eq!(props["format"]["enum"], json!(["full", "compact"]));
    assert_eq!(props["max_bytes"]["type"], "integer");
    assert_eq!(props["max_bytes"]["minimum"], 1, "{props}");
    assert_eq!(props["max_bytes"]["maximum"], RENDER_MAX_BYTES, "{props}");
    assert_eq!(tool["inputSchema"]["required"], json!([]), "every argument is optional");
}

/// The fenced blocks in docs/TYPED.md (the user guide) whose fence names
/// `lang`, in order.
fn guide_blocks(lang: &str) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/TYPED.md");
    let guide = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let fence = format!("```{lang}");
    let (mut blocks, mut block, mut open) = (Vec::new(), String::new(), false);
    for line in guide.lines() {
        if !open {
            open = line == fence;
        } else if line == "```" {
            blocks.push(std::mem::take(&mut block));
            open = false;
        } else {
            block.push_str(line);
            block.push('\n');
        }
    }
    blocks
}

#[test]
fn the_user_guide_schema_examples_compile_on_builtin_enterprise() {
    // TOML schema layers (the `[ontology]` block is a config, not a layer).
    let layers: Vec<String> = guide_blocks("toml").into_iter().filter(|b| !b.starts_with("[ontology]")).collect();
    assert!(!layers.is_empty(), "the guide has a TOML example");
    for layer in &layers {
        let mut s = Schema::enterprise();
        s.extend_toml(layer).unwrap_or_else(|e| panic!("the TOML example does not compile: {e}\n{layer}"));
        assert!(s.object_types.contains_key("ticket"), "{layer}");
    }

    // `.onto` layers: the text blocks that open with a schema-language comment.
    let onto: Vec<String> = guide_blocks("text").into_iter().filter(|b| b.starts_with("//")).collect();
    assert!(!onto.is_empty(), "the guide has a .onto example");
    for layer in &onto {
        let mut s = Schema::enterprise();
        s.extend_dsl(layer).unwrap_or_else(|e| panic!("the .onto example does not compile: {e}\n{layer}"));
        assert!(s.object_types.contains_key("ticket") && s.link_types.contains_key("handled_by"), "{layer}");
    }
}
