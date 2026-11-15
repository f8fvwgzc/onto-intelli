# Typed ontology: enforced constraints, typed links and a schema language

Status: **phase 1 in progress** on `feat/typed-ontology`. This file is the contract for the work. While
the branch is open, this file wins where it and the code disagree. When the branch merges, `docs/TYPED.md`
(the user guide) and `docs/SCHEMA.md` become the reference, and this file stays as the record of why.

Revision 2 (§8 revised again after the schema-language review). Revision 1 went through an adversarial review against the code: five lenses (write path,
backward compatibility, schema evolution, surfaces, the lge seam) and 6 blockers. Revision 1 is in git
history. §13 lists what the review changed.

## 0. Scope

onto-intelli's schema already declares types. Most of what it declares is only *measured* (by the
quality report, shapes and lint), not *enforced*. Phase 1 makes a set of declarations binding on every
write. It adds typed links, gives the typed core a text form that people review and agents read, and
defines the vocabulary a code indexer maps onto.

Phase 1:

1. Property constraints: a `date` type, typed lists (`items`), numeric ranges (`min`, `max`).
2. `required` holds on update, not only on create.
3. Closed object types and closed link types.
4. Enforced `unique` tuples.
5. Typed link properties, plus cardinality bounds on both ends (`card`, `inverse_card`).
6. `instruction`: guidance for agents on object types and link types.
7. One write judge with stable check names, and a writer fence so older builds cannot bypass it.
8. Schema evolution: the planner detects existing data that a new declaration breaks.
9. A schema language (`.onto`): a parser, a printer, file layers, and a pruned rendering for agents
   (`schema.render`).
10. `builtin:code-graph`: the vocabulary for local-graph-intelli-engine ("lge").

Phase 2 holds the parts the review showed need more machinery first, and the other work this record
calls phase 2: §11.

## 1. Decisions in one place

| # | Decision |
|---|---|
| D1 | **Build, do not adopt omnigraph.** Its schema language is about 70 grammar lines, and its ideas are well grounded (PG-Schema, GQL graph types). Its engine runs on Lance, DataFusion and Arrow, which conflicts with PostgreSQL-only storage. It also has no rules, shapes, actions, governance or migrations. We take the vocabulary and the discipline of "enforced on every write", not the code (MIT). |
| D2 | **One schema model.** The new declarations are fields on the existing `PropertyDef`, `ObjectType` and `LinkType`. The schema language is a front end that produces the same `Schema`, and TOML and JSON keep working. A change still travels as a `SchemaChangeSet` through plan, then apply or propose. No new change-set op and no new migration kind exist in phase 1. |
| D3 | **Touch-scoped enforcement, defined operationally.** Value rules judge only the properties whose staged value differs from the stored one, computed after `fill_only` and `replace` resolve, plus every property of an object the write creates. Commit-end rules judge only what the commit moves: a unique tuple the commit creates or changes, and a link count the commit pushes past a bound in the wrong direction. Data that broke a rule before the write is not that write's business. |
| D4 | **Two tiers with distinct names.** Enforced: `unique` (type level), `closed`, `card`, `inverse_card`, link `properties`, and the property constraints. Measured, unchanged: `constraints.*` (`required_links`, `unique`, `stale_after_days`), shapes (including their `closed`), lint. The check names of enforced refusals never reuse a measured rule name (§6). |
| D5 | **Count and uniqueness rules are judged at the end of the commit**, over the final staged state. One `apply` can therefore create an object together with its required links, or swap two unique values. |
| D6 | **Replays are not judged by the new rules.** Writes that move or restore stored data skip the typed checks this work adds, but still pass every check that exists today. These writes are schema migrations (intent `schema.migration`), action undo (`action.undo`) and entity merge (`entity.merge`). The planner and the receipt are responsible for those writes. Without this rule, accepted legacy data would block rename, retype, merge and undo (review blockers). |
| D7 | **Compile gains no rule over constructs that compile today.** Every new compile check applies to a new field only, so every stored schema version still opens. An empty enum stays a lint finding. |
| D8 | **Writer fence.** This build sets `WRITER_VERSION = 2`. A schema commit whose resulting schema uses any phase 1 declaration raises `head.min_writer` to 2 in the same transaction. An older build then refuses to write, instead of writing unjudged or storing a schema without the declarations. (FUNCTIONS.md D15 also claims 2: whichever lands second takes the next number.) |
| D9 | **lge owns code instances; onto-intelli owns the vocabulary.** Symbols, files and call edges stay in lge's LadybugDB. Only a coarse, typed projection is written to the ontology, against `builtin:code-graph`: components, endpoints, tables and channels, plus the edges between them with provenance. |
| D10 | **Refusals do not disclose what the writer cannot read.** A refusal names another object's id only when the writer may read it. Otherwise it says "another object you cannot read" and never echoes that object's values. A card refusal omits the link count when any counted link touches an object the writer cannot read. Stored plans, proposals, their failure text and their audit events follow the same rule for property names and samples that only unreadable objects hold. |

## 2. Ground truth (verified on `main`, 15a40f2)

- `PropType` is `string | text | int | float | bool | timestamp | enum | list | json`. `timestamp` accepts any
  integer or string; `list` accepts any array.
- `required` is checked only on create. A patch with `unset`, a `null` value or `replace: true` removes a
  required property silently (`Engine::stage`, `engine.rs`).
- `validate_entity` judges the *input* properties before they are merged with the stored object.
- `constraints.unique` and `constraints.required_links` are read only by the quality report.
- `LinkType` has no properties, so `Link.props` is an unchecked map. `cardinality` is `many | one`, and
  `one` replaces the old link instead of refusing the new one.
- `strict` (default `false`) decides whether unknown kinds, properties and relations are refused.
- Every API write converges on `Engine::stage`. `commit_locked` and `stage_only` are its two callers.
  Writes hold the in-memory graph's write lock. A commit that raced another process is retried against
  the caught-up graph (`Error::Stale`). So a check made against the staged graph is race-free among
  writers that run this build, which is what D8 secures.
- Bulk writers (connector sync, ingest) commit 500 mutations per chunk, with links after upserts. Some
  links are deferred to the next sync. Connector sync pre-validates rows with `validate_entity` and skips
  bad ones.
- `head.min_writer` exists (`0009_changes.sql`) and `lock_head` honours it, but no code raises it.
- Schema migrations re-create moved objects and links through `Engine::stage`, under
  `ctx.intent = "schema.migration"`.

## 3. Property types and constraints

### 3.1 `date`

`PropType` gains `date`: a string of exactly the form `YYYY-MM-DD` that names a real calendar day.
`timestamp` is **unchanged** in phase 1 (§11).

Wherever the code chooses or coerces by type, `date` is handled as follows:

| Code path | Handling of `date` |
|---|---|
| Connector coercion (`objects.rs`) | a date or date-time string, or epoch milliseconds, becomes `YYYY-MM-DD`; anything else is cleared, as for `timestamp` |
| `convert` migration | the same coercion |
| Explorer filters and the UI | ordered comparison as strings, which is exact for this format |
| Search text | not searchable text, like `timestamp` |
| Induction and the catalog builder | unchanged in phase 1: they keep proposing `timestamp`, and their tests pin that |

### 3.2 New fields on `PropertyDef`

```rust
/// Smallest allowed number (inclusive): numbers, and each element of a numeric list.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub min: Option<f64>,
/// Largest allowed number (inclusive).
#[serde(default, skip_serializing_if = "Option::is_none")]
pub max: Option<f64>,
/// Element type of a `list`. Absent: any array, as before.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub items: Option<PropType>,
```

Compile rules, which apply only when a new field is present (D7):

- `min` and `max` are finite. They are allowed on `int` and `float`, and on a `list` whose `items` is
  `int` or `float`. `min <= max`.
- `items` is allowed only on `list`. It may be `string`, `text`, `int`, `float`, `bool`, `timestamp`,
  `date` or `enum`, but not `list` or `json`. With `items = "enum"`, `values` must be non-empty.

Meaning:

- With `items`, the property's `values`, `pattern`, `max_length`, `min` and `max` describe each element,
  and a `null` element is refused. Without `items`, a list is unchecked, as today.
- Bounds are `f64`, so `1` and `1.0` are the same bound in TOML, JSON, gRPC and the UI.
- An integer value is compared exactly. When a bound is integral and within ±2^63, the comparison is
  between integers. Otherwise the integer is compared with the bound's floor or ceiling. A large integer
  is never rounded to `f64`.

`PropertyDef::accepts` stays the one place that decides whether a value fits. `expected()` describes the
new rules, for example "int between 0 and 150", "list of string" or "date (YYYY-MM-DD)".

## 4. Declarations on object types and link types

### 4.1 Object types

```rust
/// Property tuples no two objects of this type (or its subtypes) may share within a workspace (§4.3).
#[serde(default, skip_serializing_if = "Vec::is_empty")]
pub unique: Vec<Vec<String>>,
/// Refuse properties this type does not declare (§4.4).
#[serde(default, skip_serializing_if = "is_false")]
pub closed: bool,
/// Guidance for agents: when to create one, and when not to (at most 1,000 characters).
#[serde(default, skip_serializing_if = "String::is_empty")]
pub instruction: String,
```

`ObjectType::merge` (file layering) handles them as follows: `unique` merges by union, skipping tuples
already present (as the measured `constraints.unique` does); `closed` is set when the layer sets it; a
non-empty `instruction` replaces.

TOML spelling: `unique = [["email"], ["tracker", "number"]]` sits at the type level. It is distinct from
`[object_types.x.constraints] unique = ["email"]`, which stays measured.

### 4.2 Link types

```rust
/// Typed properties of the link itself (since, role, confidence, ...).
#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
pub properties: BTreeMap<String, PropertyDef>,
/// Refuse link properties this link type does not declare.
#[serde(default, skip_serializing_if = "is_false")]
pub closed: bool,
/// How many links of this type one source may have (§4.5).
#[serde(default, skip_serializing_if = "Option::is_none")]
pub card: Option<Card>,
/// How many links of this type may point at one target.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub inverse_card: Option<Card>,
/// Guidance for agents: when to assert this relation (at most 1,000 characters).
#[serde(default, skip_serializing_if = "String::is_empty")]
pub instruction: String,
```

`Card { min: u32, max: Option<u32> }` is written as text everywhere: `"0..1"`, `"1.."`, `"2..5"`, or `"1"`
(exactly one). Compile requires `max >= 1` and `min <= max`. `diff`'s `changed_fields` reports
`properties.<name>` for link types, as it does for object types.

### 4.3 `unique`

Compile rules (new field only):

- Each tuple is non-empty and has no repeated member.
- Each member is a property of the type (its own, inherited, or from an interface) with type `string`,
  `text`, `int`, `bool`, `enum`, `date` or `timestamp`.
- A type with a `backing` that syncs (`sync = true`), or a type with a subtype or implementer that syncs,
  may not declare `unique` in phase 1. The tuple covers subtypes (see Meaning), so one duplicate source row
  would fail its whole 500-row chunk on every crawl (§11).

Meaning: within one workspace, no two objects of the declaring type **or its subtypes** share the tuple.

- A tuple with a missing or `null` member is exempt.
- Values compare by canonical text, case-sensitively.
- For `timestamp`, the canonical form is epoch milliseconds, so `2026-01-01` equals its millisecond value.

Judging happens at commit end (D5). The judge checks every object the commit creates or whose tuple
members it changes (D3), against the other objects the commit touches and against every stored object in
scope that the commit does not replace or delete. Refusal: `unique_conflict` (D10 governs what it names).

Cost: one pass over the objects in scope, per constraint, per commit that touches that constraint, while
the graph write lock is held. On a kind of about 300,000 objects this is an estimated 50–100 ms per
touching commit (not measured). A persistent index is phase 2. A unique tuple suits a knowledge graph's
kinds (thousands to hundreds of thousands of objects). It does not suit high-volume records, which
`RECORDS.md` keeps out of the graph anyway.

### 4.4 `closed`

A kind is closed when it, or an ancestor, declares `closed = true`. On a closed kind, a write that sets or
changes (D3) a property that neither the type, nor its ancestors, nor its interfaces declare is refused
with `undeclared_property`.

`visibility` and `acl` are engine-defined row-access properties that connectors attach. Every closed type
accepts them implicitly. `strict` keeps its exact behaviour of today.

A closed link type refuses link properties it does not declare. `strict` does not close link types.

### 4.5 Link properties and cardinality

**Link properties.** Link properties are judged in `stage_link`, after the no-op check (an identical link
is not judged), against the full property map of the link being written, because a link write replaces
the link's properties. Three rules apply:

- every non-null value must fit its declaration (`bad_value`);
- every required link property must be present (`required_missing`);
- a closed link type refuses undeclared names (`undeclared_property`).

A link type without `properties` behaves as today.

**Bounds.** `card` bounds the links of the type that start at one object. `inverse_card` bounds the links
that end at one object.

- For a symmetric link type, `card` bounds the links an object takes part in at either end, and
  `inverse_card` is not allowed.
- Only stored links count, never links the reasoner derives.
- `cardinality = "one"` keeps its meaning (linking again replaces the old link). With it, `card.max` must
  be absent or 1, and `card.min` at most 1.
- A `card` maximum without `cardinality = "one"` refuses the extra link instead of replacing.

Compile rules (new fields only):

- `card.min > 0` requires a non-empty `from`, and `inverse_card.min > 0` a non-empty `to`.
- A link type that has a `backing`, or that a `backing.links` entry names, declares neither `card` nor
  `inverse_card`, neither bound. Sync writes those links on a later pass by design (§11), and a maximum
  would fail a sync chunk.
- `card.min > 0` is refused when a `from` kind, a subtype of one, or an implementer of an interface it
  names syncs from a backing (`backing.sync = true`): sync creates those objects without the link. For a
  symmetric link type `card` counts either end, so a synced kind in `from` or `to` refuses the minimum.
  `inverse_card.min > 0` is refused for the same reason when a `to` kind (or a subtype or implementer of
  one) syncs.
- A connector purge deletes objects with ordinary `Delete` mutations, so a purge is judged like any
  delete.

Judging happens at commit end, and judges the delta (D3):

- An object the commit creates, whose kind is an allowed source (or target) of a link type with bounds,
  is held to the plain bounds.
- An object that existed before the commit, and whose links of the type the commit adds or removes
  (including links removed because the other end was deleted), is refused when either holds:
  - `card_max`: after > max and after > before;
  - `card_min`: after < min and after < before.

So an object whose type needs a link arrives in the same `apply` as that link (`EntityInput.links` does
this in one upsert). An acknowledged violator can still be repaired step by step.

### 4.6 `required` on update

After an update's properties are merged, a required property that the object held before must still be
held. Removing it is refused with `required_removed`, whether the removal comes from a `null`, a patch
`unset`, or a `replace: true` that omits it. An object that already lacked a required property can still
be written (D3).

Migrations are replays (D6). `convert` and `drop_values` on a required property therefore keep working,
and the plan warns with a count.

## 5. Agent guidance: `instruction`

`instruction` is text written to steer agents: when to create the object or assert the relation, and when
not to. It reaches agents through `schema.render` and `get_schema`.

Text that steers agents can also be planted. Two safeguards apply:

- The plan lists instruction changes like any other field change.
- `schema.render` prints it inside the declaration it belongs to, never as free text.

Changes from agents arrive only as proposals that a person approves, as for every other schema change.

## 6. The write judge and its check names

A refusal raised by a phase 1 rule is an `Error::Invalid` whose message ends in ` [check: <name>]`.
`Error::check()` reads the name back from the end of the message. Error variants, HTTP statuses and gRPC
codes are unchanged. Messages raised by existing checks are unchanged too: tests and clients match on them.

| Check | Raised when | Judged |
|---|---|---|
| `bad_value` | a changed value does not fit its range, its element type, or `date` (existing type and enum failures keep their current text) | per mutation |
| `required_removed` | an update removes a required property that the object held | per mutation |
| `required_missing` | a link lacks a required link property | per mutation |
| `undeclared_property` | a closed type or closed link type receives an undeclared property | per mutation |
| `unique_conflict` | two objects in scope share a unique tuple | commit end |
| `card_min` | an object moves below the minimum of `card` or `inverse_card` | commit end |
| `card_max` | an object moves above the maximum of `card` or `inverse_card` | commit end |

The commit-end judge runs in both callers of `stage`: `commit_locked` and `stage_only`. Action plans
(`plan_on`) do not stage their mutations, so an action plan can pass and its commit still be refused.
That is reported at apply time, as a failed precondition is today.

Connector row sync pre-validates rows with `validate_entity`, which applies the per-mutation rules. A
commit-end refusal fails the chunk, as any refusal does today. §4.3 and §4.5 keep the commit-end rules off
the link types and object types that sync writes.

`Store::bulk_import` (used only by the benchmark and by tests) does not go through `stage`, as today.

## 7. Schema evolution

### 7.1 Detectors

The planner gains detectors for the new declarations. A detector runs only when the **effective** rule
differs between the base and the new schema for a kind or link type in scope. Effective means after
inheritance and interfaces. For example, a type that starts to extend a closed parent becomes closed.

| Effective change | Stored data that breaks | Resolved by |
|---|---|---|
| a `unique` tuple added, or its scope widened | objects that share the tuple | fixing the data first, or `acknowledge { check: "unique_conflict" }` |
| `closed` turned on | objects that hold undeclared properties (not `visibility` or `acl`) | `drop_values { kind, property }` per property, or `acknowledge { check: "undeclared_property" }` |
| link `properties` added or changed, or link `closed` turned on | links whose properties do not fit | `delete_links`, or `acknowledge { check: "link_properties" }` |
| `card` or `inverse_card` added or tightened | objects below the minimum or above the maximum | `delete_links` or `keep_latest` for a maximum, or `acknowledge { check: "card" }` |
| `min`, `max`, `items` or `date` on a property | values that do not fit | the existing `set_default`, `convert`, `drop_values` (values already re-validated through `accepts`) |

`Migration::Acknowledge` gains an optional `check`. A bare `acknowledge` keeps its meaning today and does
not accept the new issues. An acknowledged issue stays in the data: the rule binds new writes (D3), and the
plan's warnings record the accepted count per check.

*(Phase 1 review:)* the `min`/`max`/`items`/`date` row runs through `accepts` over every kind in a change's
scope, so it is gated here like the others: a value that only a typed rule refuses, under a definition of
the property whose value rule the change leaves as it was, is data stored before that rule (an undo or a
merge restores such values, D6). It is a counted warning, not a `needs_migration` entry, and a
`set_default`, `convert` or `drop_values` still resolves it. A value issue goes with the change that alters
the property's definition for the kind, not an earlier put that only edits a description.

Removing or loosening an enforced declaration never breaks data. It is still visible: the change's reasons
and the plan's risk reasons name it (for example "drops unique (email) of person" or "opens closed type
issue"), and the risk is at least `medium`. Effective rules count here too *(phase 1 review)*: a loosening
that reaches a kind through a subtype override, an interface or a new parent is named on the kind where it
starts; a kind that leaves the scope of a tuple its old parent keeps is named on the change that moves it;
and every rule of a link property (its type, enum values, `pattern`, `max_length`) is enforced (D4), so
widening one is a loosening.

`rename_property` rewrites the property inside `unique` tuples on the declaring type and its descendants,
as it already does for `constraints.unique`. It is refused onto a name the type already has through an
ancestor or an interface, or that a subtype declares *(phase 1 review)*: the moved values would overwrite
the values held there and pass the tuple over that name unjudged.

### 7.2 Config mode

In `schema_mode = config`, a file change is recorded as a version with no plan, exactly as today. New
enforced declarations then bind from the next open, and existing data is not checked. This is the existing
config-mode contract, and docs/TYPED.md says so. Every replica must run the same files.

## 8. The schema language (`.onto`)

The schema language is a text form of the typed core: interfaces, object types and link types. Rules,
shapes, metrics, action types, automations, glossary, analysis, `derived`, `constraints` and `backing`
stay in TOML or JSON. A `.onto` file is an **extend layer** (`[ontology] extend = ["schema/domain.onto"]`).
The base schema stays TOML or built-in: a `.onto` base is refused, because the language has no name or
version.

```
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
```

### 8.1 Grammar

```
file        = { decl } ;
decl        = interface_decl | type_decl | link_decl ;
interface_decl = "interface" name { annotation } [ "{" { prop_decl | "link" name } "}" ] ;
type_decl   = "type" name [ "extends" name ] [ "implements" name { "," name } ]
              { annotation } [ "{" { prop_decl } "}" ] ;
link_decl   = "link" name ":" endpoints "->" endpoints
              { annotation } [ "{" { prop_decl } "}" ] ;
endpoints   = "*" | name { "|" name } ;
prop_decl   = name ":" type_ref [ "!" ] { annotation } ;
type_ref    = "[" elem "]" | scalar ;
elem        = "string" | "text" | "int" | "float" | "bool" | "timestamp" | "date" | enum ;
scalar      = elem | "json" | "list" ;
enum        = "enum" [ "(" word { "," word } ")" ] ; (* bare: an enum without values *)
annotation  = "@" ident [ "(" arg { "," arg } ")" ] ;
arg         = string | number | range | word ;
range       = [ number ] ".." [ number ] ;          (* at least one bound *)
word        = ident | string ;
name        = ident | string ;
ident       = ( letter | "_" ) { letter | digit | "_" | "-" } ;
number      = [ "-" ] ( "0" | digit19 { digit } ) [ "." digit { digit } ] [ ( "e" | "E" ) [ "+" | "-" ] digit { digit } ] ;
string      = '"' ... '"'   (* escapes: \" \\ \n \r \t \u{X…}; a raw newline is an error *)
            | "'" ... "'" ; (* literal: no escapes, for regular expressions; no raw newline *)
```

**Annotations attach by position.** Container annotations (type, link, interface) appear only in the
header, between the name (or `extends` / `implements` / endpoints) and `{`. Inside a body, every annotation
belongs to the member before it.

**Required is marked, optional is the default.** A bare type is optional, as in TOML and JSON, and `!` marks
a required property. An omission therefore fails open. For the default schema the printer writes 2 markers
instead of 90.

**Lexical rules:**

- Comments run from `//` to the end of the line. There are no `#` comments, because colours are strings:
  `@color("#rrggbb")`.
- A line ends at `\n`, `\r\n` or a lone `\r`, for comments, for the raw line break a string may not hold,
  and for diagnostic positions. *(Stage 4 fix: a lone `\r` was whitespace, so a file with classic Mac line
  breaks reported every error on line 1 and a comment ran to the end of the file.)*
- A fraction needs a digit after the `.`, so `1..5` lexes as `1`, `..`, `5`, and `-5..-1` splits
  correctly.
- A number may not be directly followed by an identifier character. An integer is read as `f64`;
  `min` and `max` are `f64` (§3.2).
- `->` is one token. `-` continues an identifier only when a letter or digit follows it.
- Keywords are words only where the grammar expects them. `type: string` is a property named `type`. In an
  interface body, `link` followed by `:` starts a property.
- A name, enum value, state, inverse name or endpoint that does not match `[A-Za-z_][A-Za-z0-9_]*` is
  written as a double-quoted string. This covers `^rel` interface links.

**Edge forms:**

- Empty parentheses are an error.
- `@range` needs `..` and at least one bound.
- `@card(N)` means exactly N. `..b` means `0..b`.
- A bare scalar `enum` is an enum without values. Compile keeps such an enum legal (D7, a lint finding),
  so the printer must be able to write it; `enum()` is still an error. *(Added in stage 4: the grammar of
  revision 2 required values, which left a stored schema the language could not express.)* `[enum]` is
  different: it is a list of enum (§3.2), whose values must be non-empty, so compile refuses it without
  values and no stored schema holds one. Write `[enum(a, b)]` (`@values` is refused on it, §8.2).
  *(Corrected in the phase 1 review.)*

`*` endpoints mean "any kind" (an empty `from` or `to`).

### 8.2 Annotations

| On | Annotation | Field |
|---|---|---|
| object-type property | `@unique` | adds a one-member tuple to the type's `unique` |
| property | `@searchable`, `@description("…")` | `searchable`, `description` |
| property | `@pattern("…")`, `@max_length(n)`, `@range(a..b)` | `pattern`, `max_length`, `min`/`max` |
| property | `@values(a, b)` | `values` of a property whose type is not an enum (an enum's values go in `enum(…)`) |
| type | `@unique(a, b)`, `@closed` | `unique`, `closed` |
| type | `@states(…)`, `@terminal(…)`, `@alert(…)` | `states`, `terminal_states`, `alert_states` |
| type | `@description`, `@instruction`, `@label`, `@category(actor)`, `@color("#rrggbb")`, `@icon("…")` | same names |
| interface | `@description` | `description` |
| link | `@card(a..b)`, `@inverse_card(a..b)`, `@one` | `card`, `inverse_card`, `cardinality = "one"` |
| link | `@inverse(name)`, `@symmetric`, `@transitive`, `@dependency`, `@provenance`, `@weight(0.8)`, `@closed` | same names |
| link | `@description`, `@instruction`, `@label` | same names |

An unknown annotation, or one in the wrong place, is an error. `@unique` on an interface property or a
link property is an error.

*Added in stage 4:* `@values`. `PropertyDef.values` is serialized for every type, and compile accepts it on
a type other than `enum` (where nothing reads it). Without `@values` such a property could not round-trip.
On an `enum` or `[enum(…)]` property, `@values` is an error.

*Unique tuples (stage 4 fix):* a type's header `@unique(…)` tuples are read verbatim, in the order written, a
repeated tuple included. Compile accepts a repeated tuple in one layer, so a stored schema may hold one, and
the round trip must keep it. A property's `@unique` adds its one-member tuple after the header's, unless the
header already lists that tuple. Merging a layer onto an existing type still unions (§4.1), so there a
repeated tuple is added once.

### 8.3 Parser, diagnostics, layering

`dsl::parse(text) -> Result<Layer, Vec<Diagnostic>>` is a hand-written lexer and recursive-descent parser
with no new dependency. It reports every error it can. Recovery skips to the next declaration keyword at
brace depth 0. `Diagnostic { line, column, message }` is 1-based.

The parser enforces these bounds:

- input of at most 1 MiB;
- at most 100 diagnostics, then an overflow note.

The parser also reports, beyond the grammar *(recorded in stage 4)*:

- a type, link type, interface or property declared twice in one text (a layer states each once; the second
  would silently replace or merge into the first);
- a missing `}`, at the declaration keyword that follows it (a keyword followed by `:` is still a property
  named like it), so the next declaration parses normally on top of the depth-0 recovery;
- `[enum]` without values, at its `[` ("a list of enum needs its values: [enum(a, b)]"), rather than leaving
  it to compile's error in TOML terms *(phase 1 review)*;
- a `@weight` beyond a finite number, at the annotation, like a `@range` bound *(phase 1 review)*.

A message names input text the way the printer writes a name: bare when it is a plain name, otherwise
quoted with its control characters escaped, so every diagnostic stays on one line *(phase 1 review)*.

Repeated interface links (`link assigned_to` twice in one interface body) are accepted and kept as written,
as a repeated entry of `links` is in TOML; compile does not refuse one, so a stored schema may hold one and it
must round-trip *(recorded in the phase 1 review)*.

`Schema::extend_dsl(text)` merges the layer with the same function that merges a TOML layer. Split
`extend_toml` into parsing plus a shared `extend_layer`, then compile. The merge rules:

- Object types merge field by field.
- Link types and interfaces are **last-wins by name** in every format: the built-in layers depend on
  replacement.
- A link type that comes from a `.onto` layer keeps the previous definition's `backing` when it has none,
  because the language cannot express backing and must not clear it.

`extend_toml` mutates before compiling. Callers that must not be left half-merged layer on a clone, as
`packs::with_pack` does.

A path ending in `.onto` is recognised in `Schema::from_file` and `Schema::extend_file`, the two places
every schema file path reaches. Both `extend` layers and `Schema::load` go through them; a base `.onto` is
refused there.

An input that starts with a render marker (§8.4) is refused: "render with format full and no kinds to edit".
*(Stage 4 fix:)* a marker line below leading `//` comments, anywhere before the first token, is refused too,
so a note pasted above a rendering does not make it pass for an editable layer. The whitespace skipped before
it is the lexer's (space, tab, CR, LF); any other character is a lexical error, as it is everywhere.

### 8.4 Printer and rendering for agents

`dsl::render(schema, options) -> Rendered` prints the typed core. The output is deterministic and
byte-stable for a given schema and options, which keeps provider prompt caches warm. The layout rules:

- Map keys are sorted (interfaces, object types, link types, properties).
- Every list prints in stored order: `states`, terminal and alert lists, `implements`, enum values,
  `from`, `to`, interface links and unique tuples. Order carries meaning in the model.
- A type prints its own fields only, never inherited ones.
- Container annotations go in the header. Unique tuples print there too, in stored order (`@unique(email)`),
  never as a property's `@unique`, so their order survives the round trip.
- `weight` prints with Rust's `f32` `Display` (the shortest round-trip form, `0.8`) and is omitted when
  it is 1.0. `min` and `max` print with `f64` `Display`.
- Strings escape `"`, `\` and every character below 0x20 plus 0x7F. A pattern is written as '…' when
  it holds no `'` and no control character, otherwise as "…".

The options:

- `format`: `full` prints every covered field. `compact` is for agents. It drops `label`, `color`, `icon`,
  `weight` and property descriptions, and keeps types, constraints, states, cardinality, type and link
  descriptions, and instructions. An interface's description counts as a type description and is kept.
- `kinds`: the object types or interfaces to focus on. The output holds the closure C of the focus kinds,
  their ancestors and their interfaces. It also holds:
  - every link type whose `from` or `to` side is empty, or names an endpoint e with `kind_is(k, e)` for
    some k in C;
  - every link type named in the `links` of an included interface.

  Implementers of a focused interface, and kinds at the far end of included links, appear only in a
  comment (`// also referenced: person, team`), never as declarations. An unknown focus name is an error.
  *(Stage 4 fix:)* the far end of an included link is its `to` side when its `from` side is empty or touches
  C (as above), and its `from` side when its `to` side does; a kind that only shares a side with C is not listed. An
  included interface that names a link also stands at the near end of the direction it names (`rel` at
  `from`, `^rel` or an inverse name at `to`, both for a symmetric link).
- `max_bytes`: stop at a declaration boundary. `truncated` and `omitted` say what was left out (each
  omitted declaration as its keyword and name: `type ticket`, `link assigned_to`). The default
  is 32 KiB on the action and MCP surfaces, and none in the library or CLI. *(Stage 4 fix:)* the bound
  counts every byte of `text`. The marker line always stays, so a `max_bytes` smaller than the marker line
  yields the marker alone (a rendering for reading must never pass for an editable layer). After it, the
  `// also referenced` comment and then each declaration either fit whole or are left out together with
  everything after them. A bounded rendering is therefore a prefix of the unbounded one, and `truncated`
  holds exactly when `omitted` is non-empty. A truncated `full` rendering without `kinds` carries no marker:
  it holds whole declarations only, so it is still a valid layer of what it holds.

A `compact` or `kinds` render starts with a marker line, `// onto render: compact kinds=issue,task`, so
that it is never mistaken for an editable layer.

`Rendered { text, kinds, link_types, truncated, omitted }`.

**Round trip.** For every composition in `tests/lint.rs` combos, let S be the composed schema. Then
`Schema::empty().extend_dsl(render(S, full))` holds the same interfaces, object types (without `derived`,
`constraints` and `backing`) and link types (without `backing`), compared as `serde_json::Value`s. Also,
`changes_between(S, S.extend_dsl(render(S, full)))` is empty.

## 9. Surfaces

| What | Library | Action | CLI | MCP |
|---|---|---|---|---|
| Render the typed core | `dsl::render` | `schema.render` (read) | `onto schema render [--format full\|compact] [--kind k]… [--max-bytes n]` | `render_schema` |

Two rules apply to `render_schema` and `get_schema`:

- `render_schema` returns `Rendered.text` verbatim as its text content, and only
  `{ kinds, link_types, truncated, omitted }` as structured content. The rendering is not repeated as
  escaped JSON.
- The tool belongs to the authoring, governance, retrieval and reasoning profiles. `get_schema` is
  unchanged.

On gRPC, `schema.render` gets an rpc and a `BUILTIN_ROUTES` row. HTTP serves it through
`/v1/call/schema.render`. The ask system prompt does not change in phase 1.

The UI's property type list gains `date`. Fields the form has no control for are carried through as they
are today.

## 10. `builtin:code-graph`: the seam with lge

lge indexes source code into LadybugDB: files, symbols, calls and imports, with provenance on every edge.
That graph changes on every commit and reaches millions of nodes. It does not belong in onto-intelli's
in-memory graph. What the ontology needs from it is the architecture-level picture: which components
exist, and what each one exposes, calls, reads, writes, publishes and consumes.

`builtin:code-graph` is that vocabulary. It is authored in TOML and layered after `builtin:code` and
`builtin:data-catalog`. It is a plain built-in package, opt-in through `[ontology] extend`. In a hub that
setting covers every tenant, and a per-tenant registry pack is phase 2. The pack is marked preview, and it
names the projection version it follows (`projection = 1`), not lge's storage schema version.

| lge | Ontology | Identity (unique tuple) |
|---|---|---|
| one index run | `code_index` | `source` |
| `Service` (a directory unit) | `code_component` | `(source, path)`; `path` is `Service.root`, `.` for the root |
| `ApiEndpoint` (not placeholders) | `api_endpoint` | `(source, http_method, route)`; `route` is lge's normalized route (parameters as `{}`), so routes lge merges are one object |
| `DbTable` | `code_table` | `(source, name)`; `name` is lower-cased, as lge's id is |
| `Queue` | `message_channel` | `(source, name)` |
| `DEPENDS_ON` (service to service) | `component_depends_on` | |
| `EXPOSES_API`, `CALLS_API` | `exposes_api`, `calls_api` | lifted from symbols to their service |
| `READS_FROM`, `WRITES_TO` | `reads_table`, `writes_table` | lifted |
| `PUBLISHES`, `CONSUMES` | `publishes_to`, `consumes_from` | lifted |
| `File`, `Symbol`, `CALLS`, `IMPORTS`, `INHERITS`, `IMPLEMENTS`, `REFERENCES`, `TESTED_BY`, `CONTAINS` | not exported | stay in lge |

Rules of the vocabulary:

- **`source`** is a caller-supplied index name, 1–40 characters of `a-z 0-9 _ -`, and unique per store,
  because ids are global. Use the repository connector's name, so that `repository:{source}` exists.
- **`component_depends_on`** means "needs code, an endpoint, a table or a queue of the other component".
  lge derives it from imports, inheritance and references as well as calls, and from shared endpoints,
  tables and queues. It is not `dependency = true`, so code cycles stay out of work-item reports.
- **Observed link types are closed.** They carry lge's provenance as typed link properties: `confidence`
  (float 0..1, required), `method` (`static | inferred`, required), and the optional `evidence_file`,
  `start_line` and `end_line`. lge's `unresolved` edges are never exported. Every edge of one run has the
  same `commit`, so the commit is not a link property: `code_index` carries `commit`, `dirty`,
  `service_depth` and `projection`.
- **Link names are new**, so they never collide with relations another connector manages (the repository
  connector prunes `depends_on`). Inverse names are checked against every built-in package and pack.
- **No link type in the pack declares a minimum.** Exports arrive in chunks.
- **`code_component` is not `service`.** An lge service is a directory; an enterprise `service` is a
  running thing with health states. `code_component -runs_as-> service` links the two, and people or
  deployment connectors write it. `code_component -in_code_index-> code_index` and
  `code_index -indexes_repository-> repository` tie the projection to the repository.

The ids follow a frozen recipe, because lge has to compute them. Each key part is escaped (`%` to `%25`,
`.` to `%2E`, `>` to `%3E`, and control characters to `%XX`), and the parts are joined with `.`. The id is
`{kind}:{parts}`. An id must be at most 256 bytes, and the exporter skips and reports any node whose id
would be longer.

The contract for lge (no lge change in this phase):

- the export runs in the process that owns the database;
- it is complete for its source and byte-stable;
- it is a JSONL file of mutations in a fixed order: the `code_index` upsert, then object upserts without
  links (sorted by kind and id), then `{"op":"link",...}` lines (sorted).

Pruning removed things belongs to the future connector.

*Stage 6 notes (as built; docs/CODE_GRAPH.md is the contract for lge):*

- *Preview and projection* are two new optional fields of the existing package metadata, `[pack]`
  (`preview = true`, `projection = 1`). The package carries a `[pack]` table (id, title, version 0.1.0,
  `requires = ["enterprise"]`) but is not an industry pack: it is not in the pack registry or the
  marketplace. Industry packs serialize as before. Unknown `[pack]` keys were always ignored, so both
  fields read leniently: a value of another type (`preview = "beta"`, `projection = "1"`) reads as absent
  and the layer loads as it did before; the package's own values are pinned by a test.
- *`in_code_index`* runs from every projected kind (`code_component`, `api_endpoint`, `code_table`,
  `message_channel`), not only components, so an index lists everything it holds and the future connector
  can find what a new run lacks. It and `indexes_repository` are closed, carry no properties and are
  single-valued (`cardinality = "one"`, no `card`). `runs_as` stays open. Object types are not closed;
  only the observed link types are (as above).
- *Inverse names:* `component_required_by`, and `exposed_by_component`, `called_by_component`,
  `read_by_component` (`read_by` belongs to data-catalog), `written_by_component`,
  `published_by_component`, `consumed_by_component`, `runs_code`, `code_index_of`, `indexed_by`.
- *`code_table.name`* is held lower-cased by the pattern `^[^A-Z]+$`. The schema's regular expressions
  (regex-lite) have no Unicode case classes, so non-ASCII capitals are the exporter's to lower-case.
- *Control characters* (Unicode category Cc, U+0000 to U+001F and U+007F to U+009F) escape to `%XX` per
  UTF-8 byte, so U+0085 is `%C2%85`. `onto_core::code_graph::id` also refuses an unknown kind, the wrong
  number of parts, an empty part and an invalid `source`; for valid input it is exactly the recipe.
  docs/CODE_GRAPH.md names the two data refusals (empty value, invalid `source`) as recipe step 6, and its
  Python reference returns `None` for them too.
- *Ids ending with `:`* are refused by the engine (`invalid id`), and the recipe never escapes `:`, so a
  last key part such as a channel `events:` gives one. `code_graph::id` refuses such an id beside the
  256-byte limit, and the exporter skips and reports the node like a long one. The escaping is unchanged.
- *Line form,* so that "byte-stable" is checkable: keys in a fixed order (`op` first), the keys of `props`
  sorted, `props` left out when empty, no whitespace, raw UTF-8; links sorted by `from`, `rel`, `to`. The
  `indexes_repository` line needs `repository:{source}` to exist before the export is applied (`onto
  ingest` stops at a refused chunk and leaves the earlier chunks applied). An object skipped for its id
  takes its edges with it. A property the exporter does not know for a run is sent as `null`, which
  removes the earlier run's value (upserts merge).
- *Open before projection 1 is frozen:* two patterns, both documented in docs/CODE_GRAPH.md, refuse a
  value and with it the whole ingest chunk, so the exporter normalises or skips such values:
  - `api_endpoint.http_method` carries `^[A-Z]{1,16}$`, which refuses a wildcard such as `*` and a method
    with a hyphen such as `M-SEARCH`. lge upper-cases the method a route declares and writes `ANY` for none
    (lge-resolve `routes::http_method`); it does not filter other characters.
  - `code_index.commit` carries `^[0-9a-f]{7,64}$`. lge writes the full lower-case hex id of `HEAD`
    (lge-index `git::head_commit`, a git2 object id), which matches; an abbreviated or upper-case hash from
    another exporter does not.

  The package is a preview so that both can still change. *(Phase 1 review: the commit pattern added here.)*
- *`api_endpoint.route`* is lge's `ApiEndpoint.route`, the output of lge-core `normalize_route`: a segment
  that is wholly a parameter (`{id}`, `:id`, `<int:id>`, `[id]`, a template hole) becomes `{}`; scheme, host,
  query and fragment are dropped; a leading slash, no trailing slash. lge keeps one endpoint node per
  (method, normalized route) and points `CALLS_API` at it, so the export does too. *(Phase 1 review: the
  contract first said "as the router declares it", which lge does not keep.)*
- *Existing test scoped:* `builtin_packages_serialize_without_any_typed_key` (tests/typed.rs, stage 1)
  asserted that no built-in package uses a typed declaration. This package must, so the test now keeps
  every assertion for every package that predates the typed ontology and checks, for `code-graph`, that
  it is typed and that all its typed keys are its own.

## 11. Phase 2: what the review moved out, the rest of phase 2, and what each needs first

| Feature | Needs first |
|---|---|
| `key`: ids derived from properties | a staged *move* (old id, new id) that keeps `created_at`, revision and link history; redirects persisted by migrations; key derivation as public schema functions used by stage, the action planner (create effects), sheet ingest, pack samples and the lge exporter; a decision on tenant-wide versus workspace scope; merge semantics (key members excluded from the fill); a two-phase `rekey` migration; a by-key link target |
| Value types | op scopes over every property that names the value type; lock `touches` for them; definitions compared in authored form (stamped fields cleared) in `changes_between`, undo and locks; `value_types` in packs, locks, status and the UI; refusing a put whose stamped fields disagree with the value type |
| Strict `timestamp` | the staged move (otherwise rename and retype fail on legacy strings), and a data-only repair path (`schema.migrate`) for values that do not fit an unchanged definition |
| `schema.draft` (a text layer to a change set) | draft semantics in which a declaration replaces the fields the language covers and keeps the rest (backing, derived, constraints, presentation); `expected_version`; CLI flags for migrations and message |
| `schema.audit` | the detectors of §7.1 run over stored data with a reader predicate, and exact counts only for readers who see the whole scope |
| A persistent unique index | maintained in `Graph::index` and `unindex` and rebuilt on schema change; it lifts §4.3's cost and the ban on synced types |
| Commit-end rules for synced types | sync that drops offending rows before the commit, plus a structured judge result |
| A per-tenant registry pack for `builtin:code-graph` (§10) | a pack-registry and marketplace entry, which the package lacks today (stage 6 notes): registry metadata and description wording, and a sample data set with its one documented shape violation (`packs.rs`); a decision on whether preview packs are listed or installable; install as a live schema change, which raises that store's `min_writer` (D8) because the pack carries typed declarations |
| Typed query validation, JSON Schema per type, a query language | not designed yet. First a decision on the query surface (patterns from GQL and PG-Schema, §12, or the existing filter API), before validation or a language can be specified. JSON Schema per type needs a mapping of every property type and phase 1 constraint (`date`, `items`, `min`/`max`, enum, `required`, `closed` as `additionalProperties: false`) and a rule for stamped and derived fields |

## 12. Why these choices (research record)

- **PG-Schema** (Angles et al., SIGMOD 2023) and **GQL** (ISO/IEC 39075:2024) separate strict graph types
  from loose ones, and open record types from closed ones. `strict` and per-type `closed` are those two
  axes.
- **omnigraph** enforces `.pg` constraints on every mutation, load and merge, and bounds edges with
  `@card(min..max)` per source. §4.5 and D5 follow it. D3 and D6 are deliberately softer than its rule
  that any touch re-checks a node: onto-intelli has live data, governed migrations and acknowledged
  exceptions.
- **Agents.** Measured results on ontology-backed question answering put the gain in the check-and-repair
  loop (54% to 72% in one enterprise benchmark). A fast, plain error works as well as elaborate feedback,
  so refusals carry a stable check name and say which value broke which rule. Schema pruning cut prompt
  size by more than half in Text2Cypher work, and small models gained most: hence `kinds` and `compact`.
  Constraining reasoning output can hurt, so the ask prompt is left alone.

## 13. What the review changed (revision 1 to 2)

| Revision 1 | Revision 2 | Why (review finding) |
|---|---|---|
| `key` and `rekey` | phase 2 | Merge, action create effects, connectors and ingest name ids. Redirects are not persisted. The mover re-creates objects. Workspace scope is undecided. |
| Value types | phase 2 | Op scopes, locks, undo and import all work per op and compare whole definitions, so stamping bypassed them. |
| Strict `timestamp` | phase 2 | Rename and retype re-create objects and would fail on legacy strings, with no resolver. |
| Judged input properties | judged changed values (D3) | Re-sent unchanged legacy values, merge, undo and convert would all be refused. |
| Card bounds on the final count | judged on the delta | Repairs and unrelated deletes would be refused. |
| No fence | writer fence (D8) | Older builds would write unjudged and strip the declarations from the stored schema. |
| "Enum needs values" in compile | lint only (D7) | Stored versions holding one would stop opening. |
| Names in refusals | D10 | Refusals would disclose restricted objects. |
| `component`, `commit` link prop, `(source, name)` component key | `code_component`, commit on `code_index`, `(source, path)` | Glossary collision, churn on every commit, and unstable keys. |
| `schema.draft`, `schema.audit` | phase 2 | Merge semantics are lossy and inert; reader-predicate counts. |
| `?` marks optional, bare type required | `!` marks required, bare type optional | 90 of 92 default properties are optional; a restated property without `?` would silently become required |
| type annotations allowed inside the body | header only | a property's trailing annotations swallowed the type-level ones (the example did not parse) |
| `.onto` as base schema | extend layer only | the language has no name or version; dispatch belongs in `from_file`/`extend_file` |
| link types merge | last-wins, but a `.onto` link keeps `backing` | built-in layers depend on replacement; the language cannot express backing |
| compact/pruned output is editable | carries a render marker; far-end kinds only in a comment | layering a stub `interface x` would wipe the real interface; weights reset to 1.0 |
