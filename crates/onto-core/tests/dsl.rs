//! The schema language (docs/design/TYPED.md section 8): the parser (the
//! section 8 example, every lexical rule and edge form, diagnostics with
//! positions and recovery, the input and diagnostic bounds, no panic on any
//! input), layering (`extend_dsl` and `.onto` files), and the printer (the
//! round trip over every built-in composition and every covered field, byte
//! stability, compact and pruned renderings, the kinds closure, `max_bytes`).

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::Value;

use onto_core::Schema;
use onto_core::dsl::{self, Diagnostic, Format, Layer, MAX_DIAGNOSTICS, MAX_INPUT_BYTES, RenderOptions, Rendered};
use onto_core::live_schema::changes_between;
use onto_core::schema::{Card, Cardinality, Category, PropType};

/// The example of docs/design/TYPED.md section 8, verbatim.
const EXAMPLE: &str = r#"
interface work_item {
  due: timestamp
  estimate_hours: float @range(0..)
  link assigned_to
}

type person @category(actor)
  @description("Human member of the workspace.")
{
  email: string! @unique @pattern('^[^@\s]+@[^@\s]+$')
  full_name: string!
  role: string @searchable
}

type ticket implements work_item @closed
  @unique(tracker, number)
  @states(open, triaged, closed) @terminal(closed)
  @instruction("Create one per reported problem. Link the project it belongs to in the same write.")
{
  tracker: string!
  number: int! @range(1..)
  severity: enum(low, medium, high)
  labels: [string]
}

link assigned_to: ticket | task -> person
  @card(0..1) @inverse(assignee_of) @weight(0.8)
{
  since: date
  role: enum(owner, reviewer)!
}
"#;

/// A schema that sets every field the language covers, with names,
/// strings and numbers that need quoting, escaping or exact printing.
const EVERY_FIELD: &str = r##"
[interfaces.tracked]
description = "Has an owner.\nSecond line."
properties.owner = { type = "string", description = "Who owns it" }
properties."odd key" = { type = "int", min = -5, max = 1e300 }
links = ["owned_by_x", "^watches"]

[object_types.base]
label = "Base"
description = "Base \"type\" with \\ and \t tab"
color = "#aabbcc"
icon = "box"
category = "container"
states = ["new", "in progress", "done"]
terminal_states = ["done"]
alert_states = ["in progress"]
implements = ["tracked"]
closed = true
instruction = "Make one per thing.\u0001"
unique = [["code"], ["code", "kind"]]
properties.code = { type = "string", required = true, searchable = true, pattern = '^[A-Z]{2}-\d+$', max_length = 12, description = "Code" }
properties.kind = { type = "enum", values = ["a", "b c", "1st"] }
properties.tags = { type = "list", items = "enum", values = ["x", "y"] }
properties.nums = { type = "list", items = "float", min = 0.5, max = 2.25 }
properties.raw = { type = "list" }
properties.blob = { type = "json" }
properties.when = { type = "date" }
properties.at = { type = "timestamp" }
properties.flag = { type = "bool" }
properties.body = { type = "text", pattern = "it's" }
properties.free = { type = "string", values = ["hint"] }
properties.empty_enum = { type = "enum" }
properties.tiny = { type = "float", min = 0.000000015, max = 1.5e-7 }

[object_types."sub-type"]
extends = "base"
properties.extra = { type = "int", min = 1 }

[object_types.target]

[link_types.owned_by_x]
from = ["base"]
to = ["target"]
inverse = "owns_x"
cardinality = "one"
card = "0..1"
weight = 0.35
label = "Owned by"
description = "Owner link"
instruction = "Assert when known."
closed = true
dependency = true
provenance = true
properties.since = { type = "date", required = true }
properties.role = { type = "enum", values = ["lead"] }
properties."two words" = { type = "string" }

[link_types.watches]
from = ["base"]
to = ["target"]
card = "1"
inverse_card = "2..5"

[link_types.peers]
symmetric = true
transitive = true
card = "0.."

[link_types.anything]
weight = 1e-7
"##;

fn layer(text: &str) -> Layer {
    dsl::parse(text).unwrap_or_else(|d| panic!("{text}\n{d:#?}"))
}

fn diagnostics(text: &str) -> Vec<Diagnostic> {
    match dsl::parse(text) {
        Ok(_) => panic!("{text} parsed"),
        Err(d) => d,
    }
}

/// The messages of `text`'s diagnostics, joined for `contains` checks.
fn messages(text: &str) -> String {
    diagnostics(text).iter().map(Diagnostic::to_string).collect::<Vec<_>>().join("\n")
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn full() -> RenderOptions {
    RenderOptions::default()
}

fn render(s: &Schema, options: &RenderOptions) -> Rendered {
    dsl::render(s, options).unwrap()
}

/// The typed core the language covers, by declaration: interfaces, object
/// types without `derived`, `constraints` and `backing`, and link types
/// without `backing`, as JSON values.
fn covered(s: &Schema) -> BTreeMap<String, Value> {
    let strip = |mut v: Value, keys: &[&str]| {
        if let Some(o) = v.as_object_mut() {
            for k in keys {
                o.remove(*k);
            }
        }
        v
    };
    let mut out = BTreeMap::new();
    for (n, i) in &s.interfaces {
        out.insert(format!("interface {n}"), serde_json::to_value(i).unwrap());
    }
    for (n, t) in &s.object_types {
        let v = strip(serde_json::to_value(t).unwrap(), &["derived", "constraints", "backing"]);
        out.insert(format!("type {n}"), v);
    }
    for (n, l) in &s.link_types {
        out.insert(format!("link {n}"), strip(serde_json::to_value(l).unwrap(), &["backing"]));
    }
    out
}

fn assert_same_core(a: &Schema, b: &Schema, what: &str) {
    let (a, b) = (covered(a), covered(b));
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>(), "{what}: the declarations differ");
    for (k, v) in &a {
        assert_eq!(v, &b[k], "{what}: {k} differs");
    }
}

/// Render `s` in full, read it back onto the empty schema and onto `s`,
/// and check the round trip of docs/design/TYPED.md section 8.4.
fn assert_round_trip(s: &Schema, what: &str) {
    let first = render(s, &full());
    assert_eq!(first, render(s, &full()), "{what}: render is byte-stable");
    assert!(!first.text.starts_with(dsl::RENDER_MARKER), "{what}: a full render carries no marker");
    let mut back = Schema::empty();
    back.extend_dsl(&first.text).unwrap_or_else(|e| panic!("{what}: {e}\n{}", first.text));
    assert_same_core(s, &back, what);
    let mut again = s.clone();
    again.extend_dsl(&first.text).unwrap_or_else(|e| panic!("{what}: {e}"));
    let changes = changes_between(s, &again);
    assert!(changes.is_empty(), "{what}: layering the render on the schema changes it: {changes:?}");
    assert_eq!(render(&back, &full()).text, first.text, "{what}: the read-back schema renders the same text");
}

#[test]
fn the_section_8_example_parses_to_the_expected_fields() {
    let l = layer(EXAMPLE);
    let wi = &l.interfaces["work_item"];
    assert_eq!(wi.links, strings(&["assigned_to"]));
    assert_eq!(wi.properties["due"].ty, PropType::Timestamp);
    let est = &wi.properties["estimate_hours"];
    assert_eq!((est.ty, est.min, est.max, est.required), (PropType::Float, Some(0.0), None, false));

    let person = &l.object_types["person"];
    assert_eq!(person.category, Category::Actor);
    assert_eq!(person.description, "Human member of the workspace.");
    assert_eq!(person.unique, vec![strings(&["email"])]);
    let email = &person.properties["email"];
    assert!(email.required);
    assert_eq!(email.pattern.as_deref(), Some(r"^[^@\s]+@[^@\s]+$"));
    assert!(person.properties["full_name"].required);
    let role = &person.properties["role"];
    assert!(role.searchable && !role.required);

    let ticket = &l.object_types["ticket"];
    assert_eq!(ticket.implements, strings(&["work_item"]));
    assert!(ticket.closed);
    assert_eq!(ticket.unique, vec![strings(&["tracker", "number"])]);
    assert_eq!(ticket.states, strings(&["open", "triaged", "closed"]));
    assert_eq!(ticket.terminal_states, strings(&["closed"]));
    assert!(ticket.instruction.starts_with("Create one per reported problem."));
    assert!(ticket.properties["tracker"].required);
    let number = &ticket.properties["number"];
    assert_eq!((number.ty, number.required, number.min), (PropType::Int, true, Some(1.0)));
    let severity = &ticket.properties["severity"];
    assert_eq!((severity.ty, severity.values.clone()), (PropType::Enum, strings(&["low", "medium", "high"])));
    let labels = &ticket.properties["labels"];
    assert_eq!((labels.ty, labels.items), (PropType::List, Some(PropType::String)));

    let at = &l.link_types["assigned_to"];
    assert_eq!((at.from.clone(), at.to.clone()), (strings(&["ticket", "task"]), strings(&["person"])));
    assert_eq!(at.card, Some(Card { min: 0, max: Some(1) }));
    assert_eq!(at.inverse.as_deref(), Some("assignee_of"));
    assert_eq!(at.weight, 0.8);
    assert_eq!(at.properties["since"].ty, PropType::Date);
    let role = &at.properties["role"];
    assert_eq!((role.ty, role.required, role.values.clone()), (PropType::Enum, true, strings(&["owner", "reviewer"])));

    // It layers and compiles once the kind it names exists.
    let mut s = Schema::empty();
    s.extend_dsl(&format!("{EXAMPLE}\ntype task implements work_item\n")).unwrap();
    assert!(s.kind_is("ticket", "work_item") && s.is_closed("ticket"));
    assert_eq!(s.resolve_rel("assignee_of").map(|(b, _)| b).as_deref(), Some("assigned_to"));
}

#[test]
fn every_lexical_rule_holds() {
    // Comments run from // to the end of a line; # is not a comment.
    let l = layer("// lead\ntype a // trailing\n{ x: int // after\n}\n");
    assert!(l.object_types["a"].properties.contains_key("x"));
    let d = diagnostics("type a {\n  x: int # no\n}");
    assert_eq!((d[0].line, d[0].column, d[0].message.as_str()), (2, 10, "unexpected '#': comments start with //"));

    // Numbers: 1..5 splits, negative ranges, fractions and exponents.
    let l = layer(
        "type a { i: int @range(-5..-1) f: float @range(0.5..1e3) g: float @range(..2.5E-3) h: int @range(1..5) }",
    );
    let p = &l.object_types["a"].properties;
    assert_eq!((p["i"].min, p["i"].max), (Some(-5.0), Some(-1.0)));
    assert_eq!((p["f"].min, p["f"].max), (Some(0.5), Some(1000.0)));
    assert_eq!((p["g"].min, p["g"].max), (None, Some(0.0025)));
    assert_eq!((p["h"].min, p["h"].max), (Some(1.0), Some(5.0)));
    for bad in ["@range(01..2)", "@range(1e..2)", "@range(5x..)"] {
        let m = messages(&format!("type a {{ n: int {bad} }}"));
        assert!(m.contains("runs straight into"), "{bad}: {m}");
    }
    assert!(messages("type a { n: int @range(1...) }").contains("unexpected '.'"));

    // -> is one token, with or without spaces; - continues a name only
    // before a letter or digit.
    let l = layer("link r:a->b\nlink s: a-b | c-1 -> \"d e\"");
    assert_eq!((l.link_types["r"].from.clone(), l.link_types["r"].to.clone()), (strings(&["a"]), strings(&["b"])));
    assert_eq!(l.link_types["s"].from, strings(&["a-b", "c-1"]));
    assert_eq!(l.link_types["s"].to, strings(&["d e"]));
    let l = layer("type my-type { x-1: string }");
    assert!(l.object_types["my-type"].properties.contains_key("x-1"));
    assert!(messages("type a- { }").contains("unexpected '-'"));

    // Keywords are words only where the grammar expects them.
    let l =
        layer("type type extends link implements interface { type: string link: int interface: bool extends: date }");
    let t = &l.object_types["type"];
    assert_eq!((t.extends.as_deref(), t.implements.clone()), (Some("link"), strings(&["interface"])));
    assert_eq!(t.properties.keys().collect::<Vec<_>>(), ["extends", "interface", "link", "type"]);
    let l = layer("interface i { link: string link rel link \"^other\" link link }");
    let i = &l.interfaces["i"];
    assert_eq!(i.properties.keys().collect::<Vec<_>>(), ["link"]);
    assert_eq!(i.links, strings(&["rel", "^other", "link"]));

    // Names, enum values, states, inverses and endpoints may be quoted.
    let l = layer(
        "type \"odd name\" @states(\"in progress\", done) { \"a b\": enum(\"to do\", done) \"é\": int }\n\
         link \"has-x\": \"odd name\" -> * @inverse(\"x of\")",
    );
    let t = &l.object_types["odd name"];
    assert_eq!(t.states, strings(&["in progress", "done"]));
    assert_eq!(t.properties["a b"].values, strings(&["to do", "done"]));
    assert!(t.properties.contains_key("é"));
    assert_eq!(l.link_types["has-x"].inverse.as_deref(), Some("x of"));

    // Escapes in double quotes; single quotes are literal; no raw newline.
    let l = layer(r#"type a @description("q\"b\\s\n\r\t\u{e9}\u{1F600}") { p: string @pattern('^\d+\s$') }"#);
    assert_eq!(l.object_types["a"].description, "q\"b\\s\n\r\té\u{1F600}");
    assert_eq!(l.object_types["a"].properties["p"].pattern.as_deref(), Some(r"^\d+\s$"));
    assert!(messages(r#"type a @description("\q")"#).contains("unknown escape \\q"));
    assert!(messages("type a @description(\"two\nlines\")").contains("may not span lines"));
    assert!(messages("type a { p: string @pattern('two\nlines') }").contains("may not span lines"));
    assert!(messages("type a @description(\"open").contains("unterminated string"));
}

#[test]
fn edge_forms_are_read_or_refused() {
    // Empty parentheses are an error, wherever they are.
    for text in ["type a @states()", "type a { e: enum() }", "link r: * -> * @card()"] {
        assert!(messages(text).contains("empty parentheses"), "{text}");
    }
    // @range needs .. and at least one bound.
    assert!(messages("type a { n: int @range(5) }").contains("@range needs '..' and at least one bound"));
    assert!(messages("type a { n: int @range(..) }").contains("expected a bound after '..'"));
    // @card(N) is exactly N; ..b is 0..b; a.. has no maximum.
    let l = layer("link r: a -> b @card(2) @inverse_card(..3)\nlink s: a -> b @card(1..) @inverse_card(0..1)");
    assert_eq!(l.link_types["r"].card, Some(Card { min: 2, max: Some(2) }));
    assert_eq!(l.link_types["r"].inverse_card, Some(Card { min: 0, max: Some(3) }));
    assert_eq!(l.link_types["s"].card, Some(Card { min: 1, max: None }));
    assert_eq!(l.link_types["s"].inverse_card, Some(Card { min: 0, max: Some(1) }));
    for bad in ["@card(1.5)", "@card(-1)", "@card(4294967296)", "@card(\"1\")"] {
        assert!(messages(&format!("link r: a -> b {bad}")).contains("@card takes"), "{bad}");
    }
    // * means any kind, alone.
    let l = layer("link r: * -> *");
    assert!(l.link_types["r"].from.is_empty() && l.link_types["r"].to.is_empty());
    assert!(messages("link r: * | a -> b").contains("stands alone"));
    // ! marks required; a bare type is optional.
    let l = layer("type a { r: string! o: string l: [int]! e: enum(x)! }");
    let p = &l.object_types["a"].properties;
    assert!(p["r"].required && !p["o"].required && p["l"].required && p["e"].required);
    // Types: scalars, typed lists, bare list and json, an enum without values.
    let l = layer("type a { l: list j: json d: [date] e: [enum(x, y)] n: enum t: text }");
    let p = &l.object_types["a"].properties;
    assert_eq!((p["l"].ty, p["l"].items), (PropType::List, None));
    assert_eq!(p["j"].ty, PropType::Json);
    assert_eq!((p["d"].ty, p["d"].items), (PropType::List, Some(PropType::Date)));
    assert_eq!((p["e"].items, p["e"].values.clone()), (Some(PropType::Enum), strings(&["x", "y"])));
    assert_eq!((p["n"].ty, p["n"].values.len()), (PropType::Enum, 0));
    assert!(messages("type a { l: [json] }").contains("a list holds scalar elements"));
    assert!(messages("type a { l: [list] }").contains("a list holds scalar elements"));
    assert!(messages("type a { s: strng }").contains("unknown type strng"));
    // @values covers values on a type that is not an enum; an enum's go in its type.
    assert_eq!(
        layer("type a { s: string @values(x, \"y z\") }").object_types["a"].properties["s"].values,
        strings(&["x", "y z"])
    );
    assert!(messages("type a { e: enum(x) @values(y) }").contains("the values of an enum go in its type"));
    // Header order: extends, then implements.
    assert!(messages("type a implements i extends b").contains("extends goes once"));
}

#[test]
fn annotations_attach_by_position_and_refuse_the_wrong_place() {
    assert!(messages("type a @colour(\"red\")").contains("unknown annotation @colour"));
    assert!(messages("type a @card(1)").contains("@card is not allowed on an object type"));
    assert!(messages("interface i @closed").contains("@closed is not allowed on an interface"));
    assert!(messages("link r: * -> * @states(x)").contains("@states is not allowed on a link type"));
    // Inside a body every annotation belongs to the member before it.
    let m = messages("type a { x: string @closed }");
    assert!(m.contains("@closed is not allowed on a property (type and link annotations go in the header"), "{m}");
    assert!(messages("type a { @closed x: string }").contains("@closed has no member before it"));
    assert!(messages("interface i { link r @searchable }").contains("@searchable is not allowed on an interface link"));
    // @unique belongs to object-type properties only.
    assert!(messages("interface i { x: string @unique }").contains("@unique is not allowed on an interface property"));
    assert!(messages("link r: * -> * { x: string @unique }").contains("@unique is not allowed on a link property"));
    // Arguments and repeats.
    assert!(messages("type a @closed(yes)").contains("@closed takes no arguments"));
    assert!(messages("type a @description").contains("@description needs an argument"));
    assert!(messages("type a @closed @closed").contains("@closed is given twice"));
    assert!(messages("type a @category(robot)").contains("@category takes one of"));
    assert!(messages("type a { n: int @max_length(-1) }").contains("@max_length takes whole numbers"));
    // A type repeats @unique for several tuples, and @unique on a property
    // adds a one-member tuple after them; a restated tuple is not repeated.
    let l = layer("type a @unique(x, y) @unique(z) { x: string y: string z: string @unique w: string @unique }");
    assert_eq!(l.object_types["a"].unique, vec![strings(&["x", "y"]), strings(&["z"]), strings(&["w"])]);
    // A declaration or property is declared once per layer.
    assert!(messages("type a\ntype a").contains("type a is declared twice (first at line 1)"));
    assert!(messages("type a { x: int x: int }").contains("property x is declared twice in type a"));
}

#[test]
fn a_diagnostic_stays_on_one_line_whatever_the_names_it_quotes() {
    // A quoted name or annotation argument holding a line break is written
    // escaped, so no line of the message reads as another diagnostic.
    let text = "type \"a\\nb\"\ntype \"a\\nb\"\ntype c @category(\"x\\n9:9: forged\")\ntype d { \"p\\nq\": int \"p\\nq\": int }";
    let e = Schema::empty().extend_dsl(text).unwrap_err().to_string();
    assert!(!e.contains('\n') && !e.contains('\r'), "{e}");
    for part in [
        r#"2:6: type "a\nb" is declared twice (first at line 1)"#,
        r#"not "x\n9:9: forged""#,
        r#"property "p\nq" is declared twice in type d"#,
    ] {
        assert!(e.contains(part), "{part} in {e}");
    }
    // The body a missing brace leaves open is named the same way.
    assert!(messages("type \"a\\nb\" {\n  x: int\n").contains(r#"expected '}' to close type "a\nb""#));
    // Plain names print as they are.
    assert!(
        messages("type a @category(robot)")
            .contains("@category takes one of thing, actor, container, artifact or knowledge, not robot")
    );
}

#[test]
fn a_list_of_enum_without_values_is_reported_where_it_is_written() {
    let d = diagnostics("type a {\n  x: [enum]\n}");
    assert_eq!(
        (d[0].line, d[0].column, d[0].message.as_str()),
        (2, 6, "a list of enum needs its values: [enum(a, b)]")
    );
    assert_eq!(d.len(), 1, "{d:?}");
    // With values it is a typed list; a bare scalar enum stays legal (D7).
    let l = layer("type a { x: [enum(lead, member)] y: enum }");
    assert_eq!(l.object_types["a"].properties["x"].items, Some(PropType::Enum));
    assert!(l.object_types["a"].properties["y"].values.is_empty());
    // Empty parentheses are reported once, as before.
    let d = diagnostics("type a { x: [enum()] }");
    assert_eq!(
        d.iter().map(|d| d.message.as_str()).collect::<Vec<_>>(),
        ["empty parentheses: list at least one value"]
    );
}

#[test]
fn repeated_interface_links_are_kept_as_written_like_in_toml() {
    let text = "link r: * -> *\ninterface i { link r link r }";
    assert_eq!(layer(text).interfaces["i"].links, strings(&["r", "r"]));
    let toml = Schema::from_toml("[link_types.r]\n[interfaces.i]\nlinks = [\"r\", \"r\"]\n").unwrap();
    assert_eq!(toml.interfaces["i"].links, strings(&["r", "r"]), "compile accepts the repeat");
    let mut s = Schema::empty();
    s.extend_dsl(text).unwrap();
    assert_eq!(s.interfaces["i"].links, toml.interfaces["i"].links);
    let rendered = dsl::render(&s, &RenderOptions::default()).unwrap();
    let mut again = Schema::empty();
    again.extend_dsl(&rendered.text).unwrap();
    assert_eq!(again.interfaces["i"].links, strings(&["r", "r"]), "{}", rendered.text);
}

#[test]
fn a_weight_beyond_a_finite_number_is_reported_where_it_is_written() {
    let d = diagnostics("link r: * -> * @weight(1e39)");
    assert_eq!((d[0].line, d[0].column, d[0].message.as_str()), (1, 16, "@weight 1e39 is not a finite number"));
    assert_eq!(layer("link r: * -> * @weight(0.5)").link_types["r"].weight, 0.5);
}

#[test]
fn diagnostics_carry_positions_and_recovery_reports_every_declaration() {
    let text = "\
type a {
  x: strin
}

type b @nope

type c { w: : }

link r: a -> b @card(1.5)

type d { v int }
type ok { z: int }
";
    let got: Vec<(usize, usize, String)> =
        diagnostics(text).into_iter().map(|d| (d.line, d.column, d.message)).collect();
    let want = [
        (
            2,
            6,
            "unknown type strin: expected string, text, int, float, bool, timestamp, date, enum(…), json, list or [element]",
        ),
        (5, 8, "unknown annotation @nope"),
        (7, 13, "expected a type, found ':'"),
        (9, 16, "@card takes whole numbers from 0 to 4294967295, not 1.5"),
        (11, 12, "expected ':' after the property name, found 'int'"),
    ];
    let want: Vec<(usize, usize, String)> = want.iter().map(|(l, c, m)| (*l, *c, m.to_string())).collect();
    assert_eq!(got, want);
    // A missing } is reported before the next declaration, which still parses.
    let d = diagnostics("type a {\n  x: int\ntype b { y: bad }\n");
    assert_eq!((d[0].line, d[0].column), (3, 1));
    assert!(d[0].message.contains("expected '}' to close type a"), "{d:?}");
    assert!(d[1].message.contains("unknown type bad"), "{d:?}");
    // The end of the input inside a body.
    assert!(messages("type a {\n  x: int\n").contains("expected '}' to close type a, found the end of the input"));
    // Text outside a declaration.
    assert!(messages("types a").contains("expected a declaration (interface, type or link), found 'types'"));
    // In an error message, describe names the origin once.
    let e = Schema::empty().extend_dsl("type a { x: strin }").unwrap_err().to_string();
    assert!(e.starts_with("config: schema language: 1:13: unknown type strin"), "{e}");
}

#[test]
fn input_and_diagnostics_are_bounded() {
    let big = format!("type a\n//{}", "x".repeat(MAX_INPUT_BYTES - 9));
    assert_eq!(big.len(), MAX_INPUT_BYTES);
    assert!(dsl::parse(&big).is_ok(), "exactly 1 MiB is read");
    let d = diagnostics(&format!("{big}x"));
    assert_eq!(d.len(), 1);
    assert_eq!((d[0].line, d[0].column), (1, 1));
    assert!(d[0].message.contains("1048577 bytes, more than the 1048576 (1 MiB)"), "{}", d[0].message);

    let many: String = (0..150).map(|i| format!("type t{i} @nope\n")).collect();
    let d = diagnostics(&many);
    assert_eq!(d.len(), MAX_DIAGNOSTICS + 1);
    for (i, diag) in d[..MAX_DIAGNOSTICS].iter().enumerate() {
        assert_eq!((diag.line, diag.message.as_str()), (i + 1, "unknown annotation @nope"));
    }
    assert_eq!(d[MAX_DIAGNOSTICS].message, "too many errors: stopped after 100");
    // Lexical errors count too.
    assert_eq!(diagnostics(&"#".repeat(500)).len(), MAX_DIAGNOSTICS + 1);
}

/// A type with a header tuple and a property marked @unique for each of
/// `n` properties.
fn unique_annotations(n: usize) -> String {
    let mut text = String::from("type a");
    for i in 0..n {
        let _ = write!(text, " @unique(q{i})");
    }
    text.push_str(" {\n");
    for i in 0..n {
        let _ = writeln!(text, "q{i}: string @unique");
    }
    text.push('}');
    text
}

/// How long `unique_annotations(n)` takes to parse and to layer onto an
/// existing type (the fastest of three runs each), checking that both keep
/// one tuple per property.
fn parse_and_layer_times(n: usize) -> (Duration, Duration) {
    let text = unique_annotations(n);
    assert!(text.len() <= MAX_INPUT_BYTES, "{} bytes", text.len());
    let (mut parsing, mut layering) = (Duration::MAX, Duration::MAX);
    for _ in 0..3 {
        let start = Instant::now();
        let parsed = dsl::parse(&text);
        parsing = parsing.min(start.elapsed());
        let l = parsed.unwrap_or_else(|d| panic!("{:?}", &d[..d.len().min(3)]));
        assert_eq!(l.object_types["a"].unique.len(), n, "a property's tuple the header lists is not added again");
        let mut s = Schema::from_toml("[object_types.a]\n").unwrap();
        let start = Instant::now();
        s.extend_dsl(&text).unwrap();
        layering = layering.min(start.elapsed());
        assert_eq!(s.object_types["a"].unique.len(), n);
    }
    (parsing, layering)
}

#[test]
fn many_unique_annotations_parse_and_layer_in_linear_time() {
    // Near the 1 MiB bound, and a quarter of that. The tuple bookkeeping,
    // and the merge onto an existing type, must not be quadratic in their
    // number: four times the tuples take about four times as long, where a
    // quadratic pass would take sixteen.
    let n = MAX_INPUT_BYTES / 40;
    let (parsing, layering) = parse_and_layer_times(n);
    let (parsing_quarter, layering_quarter) = parse_and_layer_times(n / 4);
    let growth = |small: Duration, large: Duration| large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    let (p, l) = (growth(parsing_quarter, parsing), growth(layering_quarter, layering));
    assert!(
        p < 10.0 && l < 10.0,
        "{n} tuples: parsing took {parsing:?} ({p:.1}x a quarter), layering {layering:?} ({l:.1}x)"
    );
}

#[test]
fn a_lone_carriage_return_breaks_lines_like_a_line_feed() {
    // A comment ends at a lone \r, so the next line still parses.
    let l = layer("// lead\rtype a // trailing\r{ x: int // after\r}\r");
    assert!(l.object_types["a"].properties.contains_key("x"));
    // Diagnostics count classic Mac line breaks as they count \n and \r\n.
    for brk in ["\n", "\r\n", "\r"] {
        let text = ["type a {", "  x: strin", "}", "", "type b @nope", ""].join(brk);
        let at: Vec<(usize, usize)> = diagnostics(&text).iter().map(|d| (d.line, d.column)).collect();
        assert_eq!(at, [(2, 6), (5, 8)], "{brk:?}");
    }
    let d = diagnostics("\r  // onto render: full kinds=issue\rtype a\r");
    assert_eq!((d[0].line, d[0].column), (2, 3));
    assert!(messages("type a @description(\"two\rlines\")").contains("may not span lines"));
}

/// Feed `text`, every prefix of it and a deterministic set of byte
/// mutations of it to the parser.
fn parse_without_panic(text: &str) {
    for (i, _) in text.char_indices() {
        let _ = dsl::parse(&text[..i]);
    }
    let _ = dsl::parse(text);
    let replacements =
        [b'"', b'\'', b'{', b'}', b'(', b')', b'@', b'.', b'-', b'\\', b'\n', b'\r', b'0', b'x', b'|', 0xC3, 0x80];
    let bytes = text.as_bytes();
    for (n, i) in (0..bytes.len()).step_by(3).enumerate() {
        let mut mutated = bytes.to_vec();
        mutated[i] = replacements[n % replacements.len()];
        let _ = dsl::parse(&String::from_utf8_lossy(&mutated));
        mutated.remove(i);
        let _ = dsl::parse(&String::from_utf8_lossy(&mutated));
    }
}

#[test]
fn no_input_makes_the_parser_panic() {
    let every = Schema::from_toml(EVERY_FIELD).unwrap();
    let enterprise = Schema::enterprise();
    let pruned = render(&enterprise, &RenderOptions { kinds: strings(&["issue"]), ..full() }).text;
    let unmarked: String = pruned.lines().skip(1).map(|l| format!("{l}\n")).collect();
    for text in [EXAMPLE.to_string(), render(&every, &full()).text, pruned, unmarked] {
        parse_without_panic(&text);
    }
    for text in ["", "\u{feff}", "@", "\"\\u{", "'", "1e", "-", "->", "..", "type", "link r:", "interface i { link"] {
        let _ = dsl::parse(text);
    }
}

#[test]
fn layers_merge_by_the_rules_of_each_format() {
    // Object types merge field by field.
    let base = Schema::enterprise();
    let mut s = base.clone();
    s.extend_dsl("type issue { severity: int @range(1..4) }").unwrap();
    let issue = &s.object_types["issue"];
    assert_eq!(issue.properties["severity"].max, Some(4.0));
    assert_eq!(issue.properties["priority"], base.object_types["issue"].properties["priority"]);
    assert_eq!(issue.states, base.object_types["issue"].states);
    assert_eq!(issue.description, base.object_types["issue"].description);

    // Link types and interfaces are last-wins by name.
    assert_eq!(base.link_types["manages"].weight, 0.8);
    s.extend_dsl("link manages: person -> team @inverse(managed_by)").unwrap();
    let manages = &s.link_types["manages"];
    assert_eq!((manages.to.clone(), manages.weight), (strings(&["team"]), 1.0));
    let mut t = Schema::from_toml("[interfaces.i]\nproperties.p = { type = 'string' }\n").unwrap();
    t.extend_dsl("interface i { q: int }").unwrap();
    assert_eq!(t.interfaces["i"].properties.keys().collect::<Vec<_>>(), ["q"]);

    // A .onto link type keeps the backing it cannot express; a TOML layer
    // replaces the whole definition.
    let mut b = Schema::from_toml(
        "[object_types.order]\n[object_types.tag]\n[link_types.tags]\nfrom = ['order']\nto = ['tag']\n\
         backing = { source = 'wh', table = 's.order_tags', from = 'order_id', to = 'tag_id' }\n",
    )
    .unwrap();
    b.extend_dsl("link tags: order -> tag @description(\"Tags of an order.\")").unwrap();
    assert_eq!(b.link_types["tags"].description, "Tags of an order.");
    assert_eq!(b.link_types["tags"].backing.as_ref().map(|k| k.table.as_str()), Some("s.order_tags"));
    b.extend_toml("[link_types.tags]\nfrom = ['order']\nto = ['tag']\n").unwrap();
    assert!(b.link_types["tags"].backing.is_none());

    // Unique tuples merge by union (a tuple the layer repeats is added once).
    let mut v = Schema::from_toml("[object_types.a]\nproperties.x = { type = 'string' }\n").unwrap();
    v.extend_dsl("type a @unique(x) @unique(x)").unwrap();
    assert_eq!(v.object_types["a"].unique, vec![strings(&["x"])]);
    let mut u = Schema::from_toml(
        "[object_types.a]\nproperties.x = { type = 'string' }\nproperties.y = { type = 'string' }\nunique = [['x']]\n",
    )
    .unwrap();
    u.extend_dsl("type a @unique(y) @unique(x) { z: string @unique }").unwrap();
    assert_eq!(u.object_types["a"].unique, vec![strings(&["x"]), strings(&["y"]), strings(&["z"])]);

    // A text that does not parse leaves the schema as it was.
    let before = covered(&u);
    assert!(u.extend_dsl("type fresh {").is_err());
    assert_eq!(covered(&u), before);
}

/// A fresh directory for this test's files.
fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("onto-dsl-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn onto_files_are_extend_layers_only() {
    let dir = scratch("files");
    let good = dir.join("domain.onto");
    std::fs::write(&good, "type gadget { serial: string! }\n").unwrap();
    let e = Schema::from_file(&good).unwrap_err().to_string();
    assert!(e.contains("a .onto file is an extend layer, not a base schema"), "{e}");
    let e = Schema::load(good.to_str().unwrap()).unwrap_err().to_string();
    assert!(e.contains("not a base schema"), "{e}");

    let mut s = Schema::enterprise();
    s.extend_file(&good).unwrap();
    assert!(s.object_types["gadget"].properties["serial"].required);
    let mut s = Schema::enterprise();
    s.extend_source(good.to_str().unwrap(), |p: &str| PathBuf::from(p)).unwrap();
    assert!(s.object_types.contains_key("gadget"));

    // Diagnostics name the file.
    let bad = dir.join("bad.onto");
    std::fs::write(&bad, "type x {\n  y: strin\n}\n").unwrap();
    let e = Schema::enterprise().extend_file(&bad).unwrap_err().to_string();
    assert!(e.contains(&format!("{}: 2:6: unknown type strin", bad.display())), "{e}");
    // Any other path still reads as TOML.
    let toml = dir.join("layer.toml");
    std::fs::write(&toml, "[object_types.widget]\n").unwrap();
    let mut s = Schema::enterprise();
    s.extend_file(&toml).unwrap();
    assert!(s.object_types.contains_key("widget"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn renderings_for_agents_are_refused_as_layers() {
    let compact = render(&Schema::enterprise(), &RenderOptions { format: Format::Compact, ..full() });
    assert!(compact.text.starts_with("// onto render: compact\n"), "{}", &compact.text[..80]);
    let d = diagnostics(&compact.text);
    assert_eq!(d.len(), 1);
    assert_eq!((d[0].line, d[0].column), (1, 1));
    assert!(d[0].message.contains("render with format full and no kinds to edit"), "{}", d[0].message);
    let d = diagnostics("\n  // onto render: full kinds=issue\ntype a\n");
    assert_eq!((d[0].line, d[0].column), (2, 3));
    let e = Schema::enterprise().extend_dsl(&compact.text).unwrap_err().to_string();
    assert!(e.contains("render with format full and no kinds to edit"), "{e}");
}

#[test]
fn a_marker_below_leading_comments_is_still_refused() {
    let compact = render(&Schema::enterprise(), &RenderOptions { format: Format::Compact, ..full() });
    for (lead, at) in [
        ("// copied from an agent\n", (2, 1)),
        ("\u{feff}// a note\r\n\n  // another\r", (4, 1)),
        ("  // note\n\t", (2, 2)),
    ] {
        let d = diagnostics(&format!("{lead}{}", compact.text));
        assert_eq!(d.len(), 1, "{lead:?}");
        assert_eq!((d[0].line, d[0].column), at, "{lead:?}");
        assert!(d[0].message.contains("render with format full and no kinds to edit"), "{lead:?}: {}", d[0].message);
    }
    // Only the comments before the first token count: a layer may mention
    // the marker further down.
    assert!(dsl::parse("type a\n// onto render: compact\n").is_ok());
    assert!(dsl::parse("// onto rendering notes\ntype a\n").is_ok());
    // Whitespace counts as the lexer counts it: a no-break space is a
    // character the lexer refuses, not a lead before the marker.
    let m = messages("\u{a0}// onto render: compact\ntype a\n");
    assert!(m.contains("unexpected character") && !m.contains("render with format full"), "{m}");
}

#[test]
fn every_builtin_composition_round_trips_through_the_language() {
    for names in common::package_combos() {
        let s = common::layered(&names);
        assert_round_trip(&s, &format!("{names:?}"));
    }
}

#[test]
fn every_field_the_language_covers_round_trips() {
    let s = Schema::from_toml(EVERY_FIELD).unwrap();
    assert_round_trip(&s, "every field");
    let text = render(&s, &full()).text;
    // Spot checks of the layout rules.
    for needle in [
        "type base implements tracked @category(container) @closed @unique(code) @unique(code, kind) \
         @states(new, \"in progress\", done) @terminal(done) @alert(\"in progress\") @color(\"#aabbcc\") @icon(\"box\")\n",
        "  @instruction(\"Make one per thing.\\u{1}\")\n",
        "  code: string! @searchable @pattern('^[A-Z]{2}-\\d+$') @max_length(12) @description(\"Code\")\n",
        "  body: text @pattern(\"it's\")\n",
        "  empty_enum: enum\n",
        "  free: string @values(hint)\n",
        "  kind: enum(a, \"b c\", \"1st\")\n",
        "  nums: [float] @range(0.5..2.25)\n",
        "  tags: [enum(x, y)]\n",
        "  tiny: float @range(0.000000015..0.00000015)\n",
        "  \"odd key\": int @range(-5..1",
        "  link owned_by_x\n  link \"^watches\"\n",
        "type \"sub-type\" extends base {\n",
        "link anything: * -> * @weight(0.0000001)\n",
        "link owned_by_x: base -> target @one @card(0..1) @inverse(owns_x) @dependency @provenance @closed @weight(0.35)\n",
        "link peers: * -> * @card(0..) @symmetric @transitive\n",
        "link watches: base -> target @card(1) @inverse_card(2..5)\n",
        "type target\n",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in\n{text}");
    }
}

#[test]
fn header_unique_tuples_are_kept_as_written_and_round_trip() {
    // Compile accepts a repeated tuple in one layer, so a stored schema may
    // hold one: header tuples are read verbatim, so it round-trips.
    let s = Schema::from_toml(
        "[object_types.a]\nproperties.x = { type = 'string' }\nproperties.y = { type = 'string' }\n\
         unique = [['x'], ['y'], ['x']]\n",
    )
    .unwrap();
    let text = render(&s, &full()).text;
    assert!(text.contains("type a @unique(x) @unique(y) @unique(x) {\n"), "{text}");
    assert_round_trip(&s, "a repeated unique tuple");
    // A property's @unique adds its tuple after the header's, unless the
    // header already lists that tuple.
    let l = layer("type a @unique(x) @unique(x) { x: string @unique y: string @unique }");
    assert_eq!(l.object_types["a"].unique, vec![strings(&["x"]), strings(&["x"]), strings(&["y"])]);
}

#[test]
fn compact_and_pruned_renderings_are_smaller_and_marked() {
    let s = common::layered(&["enterprise", "data-catalog", "code"]);
    let full_text = render(&s, &full()).text;
    let compact = render(&s, &RenderOptions { format: Format::Compact, ..full() });
    let pruned = render(&s, &RenderOptions { kinds: strings(&["issue", "task"]), ..full() });
    let both = render(&s, &RenderOptions { format: Format::Compact, kinds: strings(&["issue", "task"]), ..full() });
    assert!(compact.text.starts_with("// onto render: compact\n"));
    assert!(pruned.text.starts_with("// onto render: full kinds=issue,task\n"));
    assert!(both.text.starts_with("// onto render: compact kinds=issue,task\n"));
    assert!(compact.text.len() < full_text.len());
    assert!(pruned.text.len() < full_text.len());
    assert!(both.text.len() < pruned.text.len() && both.text.len() < compact.text.len());
    for dropped in ["@label(", "@color(", "@icon(", "@weight("] {
        assert!(full_text.contains(dropped), "the full render has {dropped}");
        assert!(!compact.text.contains(dropped), "compact drops {dropped}");
    }
    let property_descriptions = |text: &str| {
        text.lines().filter(|l| l.starts_with("  ") && !l.starts_with("  @") && l.contains("@description(")).count()
    };
    assert!(property_descriptions(&full_text) > 0);
    assert_eq!(property_descriptions(&compact.text), 0, "compact drops property descriptions");
    assert!(compact.text.contains("  @description(\"Problem, bug or request that needs work.\")"));
    assert_eq!(compact, render(&s, &RenderOptions { format: Format::Compact, ..full() }), "byte-stable");
}

#[test]
fn compact_keeps_interface_type_and_link_descriptions_but_drops_property_ones() {
    let s = Schema::from_toml(EVERY_FIELD).unwrap();
    let full_text = render(&s, &full()).text;
    let compact = render(&s, &RenderOptions { format: Format::Compact, ..full() }).text;
    let interface = "interface tracked\n  @description(\"Has an owner.\\nSecond line.\")\n{\n";
    assert!(full_text.contains(interface), "{full_text}");
    assert!(compact.contains(interface), "an interface's description is a type description:\n{compact}");
    assert!(full_text.contains("  owner: string @description(\"Who owns it\")\n"), "{full_text}");
    assert!(compact.contains("  owner: string\n") && !compact.contains("Who owns it"), "{compact}");
    for kept in ["@description(\"Base \\\"type\\\" with \\\\ and \\t tab\")", "@description(\"Owner link\")"] {
        assert!(compact.contains(kept), "compact keeps {kept}:\n{compact}");
    }
    for kept in ["@instruction(\"Make one per thing.\\u{1}\")", "@instruction(\"Assert when known.\")"] {
        assert!(compact.contains(kept), "compact keeps {kept}:\n{compact}");
    }
    for dropped in ["@description(\"Code\")", "@label(", "@color(", "@icon(", "@weight("] {
        assert!(full_text.contains(dropped), "the full render has {dropped}");
        assert!(!compact.contains(dropped), "compact drops {dropped}:\n{compact}");
    }
}

const CLOSURE: &str = r#"
interface tracked { link owned_by }
interface other_if { x: string }
type thing_base
type ticket extends thing_base implements tracked
type bug extends ticket
type person
type team
type unrelated
type implementer implements tracked
link owned_by: tracked -> person
link about: * -> unrelated
link member_of: person -> team
link blocks: ticket -> ticket
link parent_of: thing_base -> thing_base
link far: unrelated -> team
"#;

#[test]
fn the_kinds_closure_holds_exactly_the_related_declarations() {
    let mut s = Schema::empty();
    s.extend_dsl(CLOSURE).unwrap();
    let r = render(&s, &RenderOptions { kinds: strings(&["ticket"]), ..full() });
    assert_eq!(r.kinds, strings(&["tracked", "thing_base", "ticket"]));
    assert_eq!(r.link_types, strings(&["about", "blocks", "owned_by", "parent_of"]));
    let mut lines = r.text.lines();
    assert_eq!(lines.next(), Some("// onto render: full kinds=ticket"));
    assert_eq!(lines.next(), Some("// also referenced: person, unrelated"));
    for absent in ["type bug", "type person", "type implementer", "link member_of", "link far", "interface other_if"] {
        assert!(!r.text.contains(absent), "{absent} in\n{}", r.text);
    }

    // A focused interface: its implementers and the far ends appear only in
    // the comment.
    let r = render(&s, &RenderOptions { kinds: strings(&["tracked"]), ..full() });
    assert_eq!((r.kinds.clone(), r.link_types.clone()), (strings(&["tracked"]), strings(&["about", "owned_by"])));
    assert!(r.text.contains("// also referenced: bug, implementer, person, ticket, unrelated\n"), "{}", r.text);
    assert!(!r.text.contains("type ticket"));

    let e = dsl::render(&s, &RenderOptions { kinds: strings(&["ticket", "nope"]), ..full() }).unwrap_err();
    assert!(matches!(e, onto_core::Error::Invalid(_)) && e.to_string().contains("unknown kind nope"), "{e}");

    let v = serde_json::to_value(&r).unwrap();
    let mut keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["kinds", "link_types", "omitted", "text", "truncated"]);
}

#[test]
fn the_also_referenced_comment_names_only_far_ends_and_implementers() {
    let mut s = Schema::empty();
    s.extend_dsl(
        "interface tracked { link reviewed_by }\n\
         type ticket\ntype task\ntype person\ntype team\n\
         type doc implements tracked\ntype memo\ntype reviewer\n\
         link assigned: ticket | task -> person\n\
         link reports: team -> ticket | task\n\
         link reviewed_by: doc | memo -> reviewer\n",
    )
    .unwrap();
    let also = |kinds: &[&str]| {
        let r = render(&s, &RenderOptions { kinds: strings(kinds), ..full() });
        r.text.lines().nth(1).unwrap_or_default().to_string()
    };
    // task shares a side with ticket on both links: it is not a far end.
    assert_eq!(also(&["ticket"]), "// also referenced: person, team");
    // reviewed_by is included only because tracked names it, from its from
    // side: the far end is reviewer, plus doc as an implementer, never memo.
    assert_eq!(also(&["tracked"]), "// also referenced: doc, reviewer");
    // Both sides of a link touch the closure: each is the far end of the other.
    assert_eq!(also(&["ticket", "person"]), "// also referenced: task, team");
}

#[test]
fn max_bytes_stops_at_a_declaration_boundary() {
    let s = Schema::enterprise();
    let whole = render(&s, &full());
    let declared = whole.kinds.len() + whole.link_types.len();
    let max = whole.text.len() / 2;
    let half = render(&s, &RenderOptions { max_bytes: Some(max), ..full() });
    assert!(half.truncated && !half.omitted.is_empty());
    assert!(half.text.len() <= max);
    assert!(whole.text.starts_with(&half.text));
    assert!(half.text.ends_with("\n") && whole.text[half.text.len()..].starts_with("\n"));
    assert_eq!(half.kinds.len() + half.link_types.len() + half.omitted.len(), declared);
    assert!(half.omitted.iter().all(|o| ["interface ", "type ", "link "].iter().any(|k| o.starts_with(k))));
    assert!(dsl::parse(&half.text).is_ok(), "a truncated full render still parses");

    let exact = render(&s, &RenderOptions { max_bytes: Some(whole.text.len()), ..full() });
    assert_eq!((exact.text.as_str(), exact.truncated), (whole.text.as_str(), false));
    let none = render(&s, &RenderOptions { max_bytes: Some(0), ..full() });
    assert_eq!((none.text.as_str(), none.omitted.len()), ("", declared));
    // The marker stays even when nothing else fits.
    let marked = render(&s, &RenderOptions { format: Format::Compact, max_bytes: Some(5), ..full() });
    assert_eq!(marked.text, "// onto render: compact\n");
    // Nothing is left out of an empty schema, however small the bound.
    let empty = render(&Schema::empty(), &RenderOptions { format: Format::Compact, max_bytes: Some(5), ..full() });
    assert_eq!((empty.text.as_str(), empty.truncated), ("// onto render: compact\n", false));
}

#[test]
fn max_bytes_counts_the_also_referenced_comment() {
    let mut s = Schema::empty();
    s.extend_dsl(CLOSURE).unwrap();
    let options = |max_bytes| RenderOptions { kinds: strings(&["ticket"]), max_bytes, ..full() };
    let whole = render(&s, &options(None));
    let marker = "// onto render: full kinds=ticket\n";
    let also = "// also referenced: person, unrelated\n";
    assert!(whole.text.starts_with(&format!("{marker}{also}\n")), "{}", whole.text);
    let declared = whole.kinds.len() + whole.link_types.len();
    for max in 0..=whole.text.len() + 1 {
        let r = render(&s, &options(Some(max)));
        assert!(r.text.len() <= max.max(marker.len()), "{max}: {} bytes", r.text.len());
        assert!(r.text.starts_with(marker), "{max}: the marker always stays");
        assert!(whole.text.starts_with(&r.text), "{max}: a bounded render is a prefix of the whole one");
        assert_eq!(r.truncated, !r.omitted.is_empty(), "{max}");
        assert_eq!(r.kinds.len() + r.link_types.len() + r.omitted.len(), declared, "{max}");
    }
    // The comment fits whole, or it is left out with every declaration.
    let r = render(&s, &options(Some(marker.len() + also.len() - 1)));
    assert_eq!((r.text.as_str(), r.truncated, r.omitted.len()), (marker, true, declared));
    let r = render(&s, &options(Some(marker.len() + also.len())));
    assert_eq!((r.text, r.truncated, r.omitted.len()), (format!("{marker}{also}"), true, declared));
}

#[test]
fn link_cardinality_one_and_weights_print_exactly() {
    let mut s = Schema::empty();
    s.extend_dsl("type a\nlink r: a -> a @one @weight(0.1)\nlink q: a -> a @weight(1)").unwrap();
    assert_eq!(s.link_types["r"].cardinality, Cardinality::One);
    let text = render(&s, &full()).text;
    assert!(text.contains("link r: a -> a @one @weight(0.1)\n"), "{text}");
    assert!(text.contains("link q: a -> a\n"), "weight 1 is omitted: {text}");
}
