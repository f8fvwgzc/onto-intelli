# Typed ontology

The schema does more than describe data: some declarations bind every
write. A write that breaks one is refused with a stable check name. This
page covers those declarations, the checks that enforce them, how a schema
change meets data stored earlier, and the `.onto` schema language, a text
form of the typed core that people review and agents read.

The design record, with the reasons behind each choice, is
[docs/design/TYPED.md](design/TYPED.md). The full compile rules and the
plan fields are in [SCHEMA.md](SCHEMA.md#property-types-and-typed-declarations).

## Typed declarations

| On | Declaration | Meaning |
|---|---|---|
| property | `type = "date"` | a string of exactly the form `YYYY-MM-DD` that names a real day |
| property | `items` | the element type of a `list`: `string`, `text`, `int`, `float`, `bool`, `timestamp`, `date` or `enum`. `values`, `pattern`, `max_length`, `min` and `max` then apply to each element, and a `null` element is refused |
| property | `min`, `max` | inclusive bounds on an `int`, a `float`, or each element of a numeric list |
| property | `required = true` | now also holds on update: a write may not remove a required value the object held |
| object type | `unique = [["email"], ["tracker", "number"]]` | no two objects of the type (or its subtypes) in one workspace share the tuple. Values compare as text, case-sensitively, except that a `timestamp` compares as epoch milliseconds, so `2026-01-01` equals its millisecond value; a tuple with a missing or `null` member is exempt |
| object type | `closed = true` | refuse properties the type, its ancestors and its interfaces do not declare (`visibility` and `acl` are always accepted) |
| link type | `properties` | typed properties of the link itself (`since`, `role`, ...) |
| link type | `closed = true` | refuse link properties the link type does not declare |
| link type | `card`, `inverse_card` | how many links of the type one source (`card`) or one target (`inverse_card`) may have: `"0..1"`, `"1.."`, `"2..5"`, or `"1"` for exactly one |
| object type, link type | `instruction` | guidance for agents: when to create one or assert the relation, and when not to (at most 1,000 characters) |

In TOML:

```toml
[object_types.ticket]
unique = [["tracker", "number"]]
closed = true
instruction = "Create one per reported problem. Link the person who handles it in the same write."

[object_types.ticket.properties.tracker]
type = "string"
required = true

[object_types.ticket.properties.number]
type = "int"
required = true
min = 1

[object_types.ticket.properties.labels]
type = "list"
items = "string"

[link_types.handled_by]
from = ["ticket"]
to = ["person"]
card = "0..1"
closed = true

[link_types.handled_by.properties.since]
type = "date"
```

A few limits keep these rules off data that sync writes. A type synced from
a table (`backing.sync = true`), or one with a synced subtype, may not
declare `unique`. A link type with a `backing`, or one that a
`backing.links` entry names, declares no `card` or `inverse_card`. A
minimum above 0 is refused when a kind at that end, or a subtype of it (or
an implementer of an interface it names), is synced. `[object_types.x.constraints] unique`
is different from the type-level `unique`: the quality report only measures
it, and nothing refuses a write over it.

## Checks

A refusal by one of these rules is an `invalid` error (HTTP 400, gRPC
`INVALID_ARGUMENT`) whose message ends in `[check: <name>]`:

```text
invalid: ticket.number must be int of at least 1, got 0 [check: bad_value]
invalid: ticket.note is not declared, and ticket is closed [check: undeclared_property]
invalid: account:bo and account:ada share unique (email) of account [check: unique_conflict]
```

| Check | Raised when |
|---|---|
| `bad_value` | a value does not fit its range, its element type or `date`, or a link property does not fit its declaration |
| `required_removed` | an update removes a required property the object held: a `null`, a patch `unset`, or a `replace` that leaves it out |
| `required_missing` | a link lacks a required link property |
| `undeclared_property` | a closed type or closed link type gets a property it does not declare |
| `unique_conflict` | two objects of a type and its subtypes, in one workspace, share a unique tuple |
| `card_max` | an object would have more links of a type than `card` (or `inverse_card`) allows |
| `card_min` | an object would have fewer links of a type than it needs |

Older refusals (a value of the wrong JSON type, an enum value, a pattern, a
state, an unknown property under `strict`) keep the text they always had.

A refusal never shows what the writer cannot read. It names another object
only when the writer may read it, otherwise it says "another object you
cannot read". A `card` refusal leaves out the count when a counted link
touches such an object.

## What a write is judged on

A write is judged on what it changes, not on everything the object holds.

- A new object is judged whole.
- An update is judged on the properties whose value changes, after
  `fill_only` and `replace` are merged. A value sent again unchanged is not
  judged, even if a rule declared later refuses it.
- `unique`, `card` and `inverse_card` are judged at the end of the commit,
  over its final state. One `apply` can therefore create an object together
  with the links it needs, or swap two unique values.
- An object that existed before is refused by a bound only when the commit
  pushes it further past it. An object accepted above a maximum can lose
  links one at a time.

So data stored before a rule was declared does not block unrelated writes.
The rule binds what changes from then on.

**Replays.** Writes that move or restore stored data skip these rules. They
are schema migrations, action undo and entity merge. They still pass every
older check. Without this, data accepted earlier would block a rename, a
retype, a merge or an undo. The schema plan judges what a migration writes
instead.

## Schema changes and stored data

A change set that adds or tightens a declaration is checked against stored
data, in the plan, before it applies. Only the rules that change are
checked, after `extends` and `implements` (a type that starts to extend a
closed parent becomes closed). Each break needs a migration:

| New rule | Stored data that breaks | Resolved by |
|---|---|---|
| a `unique` tuple, or a wider scope for one | objects that share it | fix the data first, or `acknowledge` with `check: "unique_conflict"` |
| `closed` | objects with undeclared properties | `drop_values` per property, or `check: "undeclared_property"` |
| link `properties`, or link `closed` | links whose properties do not fit | `delete_links`, or `check: "link_properties"` |
| `card` or `inverse_card` | objects above the maximum or below the minimum | `keep_latest` or `delete_links` above a maximum, or `check: "card"` |
| `min`, `max`, `items` or `date` | values that do not fit | `set_default`, `convert` or `drop_values` |

```json
{ "action": "acknowledge", "check": "unique_conflict", "note": "legacy duplicates, cleaned up in Q3" }
```

An acknowledged issue stays in the data. The plan warns with its count, and
the rule binds new writes. A bare `acknowledge` (no `check`) accepts none of
these issues. A value stored before a `min`, `max`, `items` or `date` rule
that the change leaves as it was (an undo or a merge restores such values)
breaks nothing: the plan warns with its count, and a later change to the
type is not blocked by it. Removing or loosening a declaration breaks nothing, but the
plan names it ("drops unique (email) of person", "opens closed type vendor")
and its risk is at least `medium`.

In `schema_mode = "config"` the files win. A file change is recorded as a
version with no plan, so new declarations bind from the next open and
stored data is not checked. Every replica must run the same files.

## The writer fence

This build writes as writer version 2. The first commit that stores a schema
using any typed declaration raises the store's minimum writer version to 2.
A shape property's `datatype = "date"` counts too, and so does a stored
change set whose `acknowledge` names a `check`. An older build then refuses
to write, instead of writing past rules it does not judge. Upgrade every
replica before the first typed declaration. Rolling back takes a schema
change, an edit of the schema files the older build loads (it refuses to
start on `date`, typed fields, `.onto` layers or `builtin:code-graph`), and
one manual SQL statement. In `schema_mode = "config"` the file edit
replaces the schema change, and this build must start once on the edited
files before the older one can open the tenant:
[STORAGE.md](STORAGE.md#upgrades-and-rollbacks).

## The schema language (`.onto`)

A `.onto` file holds interfaces, object types and link types. Rules, shapes,
metrics, action types, automations, glossary, `derived`, `constraints` and
`backing` stay in TOML or JSON.

```text
// A support desk, layered on builtin:enterprise.
type ticket @closed @unique(tracker, number)
  @states(open, triaged, closed) @terminal(closed)
  @description("A problem a customer reported.")
  @instruction("Create one per reported problem. Link the person who handles it in the same write.")
{
  tracker: string!
  number: int! @range(1..)
  severity: enum(low, medium, high)
  labels: [string]
  opened: date
}

link handled_by: ticket -> person @card(0..1) @inverse(handles) @closed
{
  since: date
  role: enum(owner, reviewer)!
}
```

- A property is optional unless `!` marks it required.
- `[string]` is a list of strings. `enum(a, b)` lists the values.
- Type and link annotations go in the header, before `{`. Inside a body, an
  annotation belongs to the property before it.
- `@range(1..)` sets `min` only. `@card(1)` means exactly one.
- `interface alertable { due: timestamp  link assigned_to }` declares an
  interface. `type incident extends issue implements alertable` inherits
  from `issue` and takes on the interface.
- `*` as an endpoint means any kind. `ticket | task` lists several.
- Comments run from `//` to the end of the line.
- A name that is not a plain identifier is written in double quotes.
  Single quotes hold a regular expression as written: `@pattern('^[a-z]+$')`.

A `.onto` file is an extend layer. The base schema stays built-in or TOML:

```toml
[ontology]
schema = "builtin:enterprise"
extend = ["builtin:data-catalog", "builtin:code", "schema/support.onto"]
```

It merges like a TOML layer: an object type merges field by field (properties
are added or replaced by name, unique tuples are added), and an interface or
link type replaces one of the same name. A link type keeps the `backing` it
had, because the language cannot express one. A parse error names the file,
the line and the column, and every error the parser could find is reported.

## Rendering the schema for people and agents

`schema.render` prints the active schema's typed core in this language. The
output is the same bytes for the same schema and options, so it keeps
provider prompt caches warm.

| Option | Meaning |
|---|---|
| `format` | `full` (default) prints every field the language covers. `compact` drops labels, colours, icons, weights and property descriptions, and keeps types, constraints, states, cardinality, descriptions of types and links, and instructions |
| `kinds` | focus on these object types or interfaces: they, their ancestors and interfaces, and the link types that touch them. Kinds at the far end of those links are listed in a `// also referenced:` comment, not declared |
| `max_bytes` | stop at a declaration boundary within this many bytes. `truncated` and `omitted` say what was left out. Default 32,768 (at most 1,048,576) on the action, gRPC, HTTP and MCP surfaces, where 0 is refused; no limit in the library and the CLI |

The result is `{text, kinds, link_types, truncated, omitted}`. A `compact` or
`kinds` rendering starts with a marker line, such as
`// onto render: compact kinds=ticket`, and a `.onto` layer that starts with
one is refused: such a rendering is for reading, not editing. A `full`
rendering without `kinds` is an editable layer.

For agents: ask for `compact` and the kinds the task touches. That keeps
the prompt small, and the `instruction` of each type and link arrives
inside its declaration.

Rendering needs the same permission as `schema.get`: it prints part of
the document `schema.get` returns, so every caller that can read the
schema can render it. The CLI fetches the document with `schema.get` and
renders it locally, which is why it has no byte limit by default.

| Library | Action | gRPC `SchemaService` | HTTP | CLI | MCP |
|---|---|---|---|---|---|
| `dsl::render(schema, options)`, `Ontology::schema_render(options)` | `schema.render` (read) | `Render` | `POST /v1/call/schema.render` | `onto schema render [--format full\|compact] [--kind k]... [--max-bytes n]` | `render_schema` |

```bash
onto schema render --format compact --kind ticket
```

```bash
onto schema render > typed-core.onto    # full, no kinds: an editable layer, for review
```

The MCP tool `render_schema` returns the rendering as its text content, and
only `{kinds, link_types, truncated, omitted}` as structured content. The
authoring, governance, retrieval and reasoning profiles offer it.
`get_schema` still returns the whole schema document as JSON.
