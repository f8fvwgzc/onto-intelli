# Live schema

The ontology schema is data. Object types, properties, link types,
interfaces, action types, rules, metrics, shapes and glossary terms can be created,
changed and deleted at runtime. This works the same through the Rust library,
the gRPC `SchemaService`, HTTP/JSON, the CLI and MCP.

Every change set goes through the same five steps:

1. **Validated.** The resulting schema must compile: references resolve,
   inverses don't collide, and rules, metrics and action types still check out.
2. **Previewed.** A dry-run impact report shows which entities and links fall
   in scope, whether the change is breaking, and the migration it implies.
3. **Migrated explicitly.** A change that breaks data in use is refused until
   every break has a migration.
4. **Versioned.** The change commits atomically with its migration as a new
   schema version. Each version holds the full document, the change list, the
   diff, who made it and why.
5. **Audited and reversible.** A `schema.change` event records the principal.
   Any version can be read back, compared, restored or undone.

Some declarations bind every write: `date`, typed lists, ranges, `unique`,
closed types, typed link properties and link cardinality. The user guide is
[TYPED.md](TYPED.md); it also covers the `.onto` schema language and
`schema.render`, the pruned rendering for agents.

## Change sets

```json
{
  "message": "track incidents",
  "expected_version": 4,
  "changes": [
    { "op": "put_object_type", "name": "incident",
      "def": { "label": "Incident", "extends": "issue", "color": "#ef4444",
               "properties": { "sev": { "type": "int" } } } },
    { "op": "put_link_type", "name": "pages",
      "def": { "from": ["incident"], "to": ["person"], "inverse": "paged_by", "cardinality": "many" } }
  ]
}
```

`expected_version` is optional. When the active version differs, the set is
refused, which gives you optimistic concurrency for editors. `override_locks: true`
lets an admin apply a change that touches locked definitions ([Locks](#locks)).

| op | fields | notes |
|---|---|---|
| `put_object_type` | `name`, `def`, `migrations?` | create or replace; `def` is an object type (`label`, `description`, `color`, `icon`, `category`, `extends`, `properties`, `states`, `terminal_states`, `alert_states`, `implements`, `derived`, `constraints`, `backing`: the table its objects come from, see [ONTOLOGY_BUILDER.md](ONTOLOGY_BUILDER.md#backing-in-the-schema); `unique`, `closed`, `instruction`: see [Property types and typed declarations](#property-types-and-typed-declarations)) |
| `delete_object_type` | `name`, `migrations?` | drops the glossary words that named it (unless another type or interface keeps the name) |
| `rename_object_type` | `from`, `to` | rewrites references; entity ids move from `from:key` to `to:key` and the old ids redirect |
| `put_property` | `object_type`, `name`, `def`, `migrations?` | `def`: `type` (string, text, int, float, bool, timestamp, date, enum, list, json), `required`, `values`, `searchable`, `description`, `pattern`, `max_length`, `min`, `max`, `items` |
| `delete_property` | `object_type`, `name`, `migrations?` | |
| `rename_property` | `object_type`, `from`, `to` | moves the values; refused onto a name the type already has through an ancestor or an interface, or that a subtype declares (the moved values would overwrite the values held there) |
| `put_link_type` | `name`, `def`, `migrations?` | `from`/`to` kinds or interfaces (empty means any), `inverse`, `cardinality` (`many`/`one`), `dependency`, `symmetric`, `transitive`, `provenance`, `weight`, `label`, `backing` (a join table), `properties`, `closed`, `card`, `inverse_card`, `instruction` |
| `delete_link_type` | `name`, `migrations?` | drops the glossary words that named it or its inverse (unless another link type keeps the name) |
| `rename_link_type` | `from`, `to` | moves links; rewrites rules, interfaces, glossary, constraints, metrics, actions |
| `put_interface` / `delete_interface` | `name`, `def` | |
| `put_action_type` / `delete_action_type` | `name`, `def` | parameters, preconditions, effects, roles, risk |
| `put_rule` / `delete_rule` | `def` / `name` | `{ name, chain: [...], infer }` or `{ name, when: [[s, p, o], ...], then: [s, p, o] }` ([Rules](#rules)) |
| `put_shape` / `delete_shape` | `name`, `def` / `name` | a shape ([Shapes](#shapes)) |
| `put_automation` / `delete_automation` | `name`, `def` / `name` | a change-triggered automation (`run_as`, `trigger`, `conditions`, `effects`; docs/design/EVENTS.md Part C). Defining one does not enable it; a changed definition stays inactive until a person enables it again. Automation definitions are visible to everyone who can read the schema, so they may not hold `env:`, `file:` or `sealed:` references. At most `[automation] max_automations` per schema, checked at apply and propose |
| `put_metric` / `delete_metric` | `name`, `def` | |
| `put_glossary_term` / `delete_glossary_term` | `section` (`kinds`, `relations`, `dimensions`), `word`, `target` | |
| `set_analysis` | `def` | root-cause, impact, scope and containment relations |

New names must match `[a-z][a-z0-9_]*`.

You do not have to write a change set by hand to model a database:
`onto model draft <connector>` drafts one from the crawled catalog (object
types backed by tables, link types from foreign keys and join tables,
action types), and `onto model apply` applies it or files it as a proposal
through the same steps as any other change set
([ONTOLOGY_BUILDER.md](ONTOLOGY_BUILDER.md)).

## Property types and typed declarations

Properties have a `type`: `string`, `text`, `int`, `float`, `bool`,
`timestamp` (an integer or any string), `date`, `enum` (one of `values`),
`list` or `json`. Strings may also have a `pattern` and a `max_length`.
These declarations come from the typed ontology (user guide:
[TYPED.md](TYPED.md); design record: docs/design/TYPED.md, phase 1). Each is checked when the schema compiles, and a schema that uses
any of them raises the store's writer version ([STORAGE.md](STORAGE.md#upgrades-and-rollbacks)):

| On | Field | Meaning |
|---|---|---|
| property | `type = "date"` | a string of exactly the form `YYYY-MM-DD` that names a real calendar day. Connector rows and a `convert` migration turn a date or date-time string, or epoch milliseconds, into its UTC day |
| property | `items` | the element type of a `list`: `string`, `text`, `int`, `float`, `bool`, `timestamp`, `date` or `enum` (with `values`). `values`, `pattern`, `max_length`, `min` and `max` then describe each element, and a `null` element is refused. Without `items` a list holds anything, as before |
| property | `min`, `max` | inclusive, finite bounds on an `int`, a `float`, or each element of a list of int or float. `1` and `1.0` are the same bound. Integers are compared exactly, never rounded |
| object type | `unique = [["email"], ["tracker", "number"]]` | property tuples that no two objects of the type or its subtypes may share in a workspace. Members are properties of the type (own, inherited or from an interface) of type string, text, int, bool, enum, date or timestamp. Not allowed on a type synced from a table, or on one with a synced subtype. A schema file layer adds its tuples to the earlier ones (a tuple already present is not repeated). Distinct from `constraints.unique`, which the quality report only measures |
| object type | `closed = true` | refuse properties that neither the type, its ancestors nor its interfaces declare |
| object type, link type | `instruction` | guidance for agents (when to create one or assert the relation, and when not to), at most 1,000 characters |
| link type | `properties` | typed properties of the link itself (`since`, `role`, ...), declared like object type properties |
| link type | `closed = true` | refuse link properties the link type does not declare |
| link type | `card`, `inverse_card` | how many links of the type one source (`card`) or one target (`inverse_card`) may have, written `"0..1"`, `"1.."`, `"2..5"` or `"1"` (exactly one). A minimum above 0 needs `from` (or `to`), and is refused when a kind of that end (or a subtype of one, or an implementer of an interface it names) is synced from a table (`backing.sync = true`), because sync creates those objects without the link; a link type that has a `backing`, or that a `backing.links` entry names, declares neither `card` nor `inverse_card` (sync writes those links on a later pass, and a maximum would fail a sync chunk); with `cardinality = "one"` the maximum is absent or 1 and the minimum at most 1; a symmetric link type takes `card` only: its minimum still needs a non-empty `from`, and is refused when a synced kind sits at either end |

Every write is judged by these declarations, on what it changes
([design/TYPED.md](design/TYPED.md) D3). An upsert or patch is judged once `fill_only` and `replace` are merged:
every property of an object it creates, and on an update the properties
whose value differs from the stored object. A value re-sent as it is stored
is not judged, even when a rule declared later refuses it, and neither is
one a commit changes and then restores: a commit that writes an object twice
is judged against what was stored, not against its own first write. An
object the commit deletes and writes again is a new object: it is judged
whole, like any create, by these rules and by `unique` and the bounds below.
Under `strict`, every property the write names must be declared, whether or
not its value changes. Properties are judged one at a time, name check then
value, in the order of the write's property map, so a write with several
faults is refused for the same one as before. A refusal by one of
these rules ends in `[check: <name>]`, which `Error::check()` reads back;
the older refusals (a value of the wrong JSON type, an enum value, a
pattern, a maximum length, a state, an unknown property under `strict`, a
required property missing on create) keep the text they always had.

| Check | Raised when |
|---|---|
| `bad_value` | a changed value does not fit its range, its element type or `date`; a link property value does not fit its declaration |
| `required_removed` | an update removes a required property the object held: a `null`, a patch `unset`, or a `replace` that leaves it out |
| `required_missing` | a link lacks a required link property |
| `undeclared_property` | a closed type (it or an ancestor declares `closed`) gets a property neither it, its ancestors nor its interfaces declare (`visibility` and `acl` are always accepted); a closed link type gets an undeclared link property |
| `unique_conflict` | an object the commit creates, or whose tuple it changes, shares the tuple with another object of the type or its subtypes in its workspace. A missing or `null` member exempts the tuple; values compare as text, case-sensitively, a timestamp as epoch milliseconds |
| `card_max`, `card_min` | an object would have more links of the type than `card` (or `inverse_card`) allows, or fewer than it needs |

Link properties are judged against the whole map a link write carries
(the write replaces it); re-sending an identical link is not judged. `unique`
and the bounds are judged at the end of the commit, over its final state, so
one `apply` can create an object together with the links it needs (an
upsert's `links` do this in one mutation) or swap two unique values. Only
stored links count. An object the commit creates is held to the plain
bounds; one that existed before is refused only when the commit pushes it
further past a bound (above the maximum with more links than before, below
the minimum with fewer), so data accepted before a bound was declared can be
repaired step by step. Links removed because their other end was deleted
count, so deleting the one target an object needs is refused. Dry runs
(sheet ingest, pack samples) report the same refusals. A refusal names
another object only when the writer may read it, otherwise "another object
you cannot read", and never shows that object's values or how many links it
has. A `card_max` or `card_min` refusal also leaves out the count when any
link it counts ends at an object the writer may not read ("project:p would
be the target of too many belongs_to links").

Writes that move or restore stored data (schema migrations, action undo,
entity merge) skip these rules and still pass every older check, so data
stored before a rule was declared does not block them ([design/TYPED.md](design/TYPED.md) D6). The plan judges
what a migration writes instead: a `set_default` value against the
definition of every kind it lands in (a supertype or interface selector
reaches stricter subtypes), `convert` output likewise, and the values a
retype, a kind rename or a property rename moves under the target
definition. A moved value that fit where it was stored but not where it
lands needs `set_default`, `convert` or `drop_values` (a change-level one
applies to the retyped objects of its type); one stored before its rule
moves on, and the plan warns with a count. Only a typed rule (`date`,
`items`, `min`, `max`) can be newer than stored data: a value an older rule
refuses (its JSON type, an enum value no longer listed after a config-mode
change, a pattern) is refused by the replay as well, so it needs a migration
like any other misfit.

## Impact and breaking changes

`schema.plan` (the dry run) returns:

```json
{
  "base_version": 4, "valid": true, "breaking": true,
  "needs_migration": ["2 issue entities are in state 'triaged', which the new schema does not allow: add map_states"],
  "warnings": [],
  "changes": [ { "op": "put_object_type", "target": "issue", "summary": "change object type issue",
                 "breaking": true, "reasons": ["…"], "entities": 214, "links": 0, "sample": ["issue:1", "…"] } ],
  "diff": { "entries": [ { "section": "object_types", "name": "issue", "change": "modified", "fields": ["states"],
                           "before": {}, "after": {} } ] },
  "entities_affected": 214, "links_affected": 0,
  "migration": { "entities_updated": 2, "entities_deleted": 0, "entities_retyped": 0,
                 "links_deleted": 0, "links_moved": 0, "mutations": 2 }
}
```

Every plan computed by the engine also carries semantic fields
([ASSURANCE.md](ASSURANCE.md#semantic-plans) explains them):

| Field | Content |
|---|---|
| `errors` | why the change set does not compile (then `valid` is false) |
| `consequences` | `{added, removed, conservative, verdict, new_over_existing_vocabulary, by_rule, samples_added, witnesses, samples_removed, fixpoint_reached, refused?, skipped?, means}`: the facts the reasoner's closure gains and loses under the planned schema, over the current graph (`refused`: terms the two runs could not spell, which make the verdict `undetermined`) |
| `risk`, `risk_reasons` | `low`, `medium` or `high`, and why |
| `locked_violations` | `[{section, name, change, touch, reason, renamed_to?, lock_reason, locked_by, overridden}]` |
| `likely_renames` | `[{section, from, to, score, evidence}]`: a delete and a put in one section that look like one rename |
| `shapes` | `{before, after, new_results, resolved, samples, complete, skipped?, means}`: the shape report's verdict and results under each schema |
| `issue_samples` | `[{check, change?, reason, sample}]`: per issue of a new enforced declaration (below), the first ids or links (`from -rel-> to`, at most 10) the planner may read; a stored plan (a proposal) holds none, and each reader of it sees their own |

`verdict` is `conservative`, `not_conservative` or `undetermined`. Plans
stored before these fields existed still load; their missing fields are
empty, except the risk: a proposal stored without one has it assessed from
its plan when it is read, rather than read as `low`. Consequences and the
shape delta are skipped, with the reason, when the graph holds more than
500,000 asserted facts.

A change is **breaking** when existing data or vocabulary in use stops being
valid:

- the kind of existing entities is removed;
- a state that entities hold is removed;
- values no longer fit a property's new type or enum;
- a property that holds values is removed;
- a relation that links use is removed;
- links no longer fit the new `from`/`to` kinds;
- a relation becomes single-valued while sources hold several links;
- an inverse name that callers use is renamed;
- the symmetry of a relation in use changes;
- a new or newly inherited enforced declaration that stored data breaks
  (below).

Renames are breaking for callers, but they migrate their own data.

The enforced declarations are checked against stored data only where the
change set alters the rule in effect, after `extends` and `implements`
(a type that starts to extend a closed parent becomes closed; renames
alone change no rule; a `unique` tuple restated on a subtype, reordered,
moved to a parent or joined by one over more members keeps the rule it
had), and over the data as the migration leaves it. Data that broke the
old rule already is not the change's business, unless the rule tightens
for it (an object acknowledged above a maximum of 2 is an issue again
under a maximum of 1; a link acknowledged for one property is an issue
again when another of its properties stops fitting; a `card` that counts
another end, because the link type turns symmetric or stops being so, is
a new bound; an object a `retype` moves into another closed kind brings
its undeclared properties under that kind's rule). Where a group of
objects sharing a `unique` tuple was accepted before and grows, only the
objects that join it are counted ("1 entities share unique (email) of
person in their workspace (1 group; 2 more accepted before)"). An issue
under a rule that stays is attributed to the change whose migration moves
the data, so that change's `acknowledge` accepts it. An issue under a rule
that tightens goes with the change that alters that rule: the put that
changes `closed`, `unique`, `extends` or `implements` of a type in the
kind's chain (or the properties a closed kind declares), not an earlier put
that only edits a description. A value that no longer fits goes with the
change that alters that property's definition for the kind (a property
change on a type of its chain, or a put of a type or interface above it
whose own definition of the property differs, or that moves the kind).
A value that only a typed rule (`min`, `max`, `items`, `date`) refuses,
under a definition of the property the change leaves as it was, was stored
before that rule (an undo or a merge restores such values, D6): it breaks
nothing, and the plan warns with a count ("1 service entities hold values
of replicas that are not int of at least 1; they were stored before that
rule (set_default, convert or drop_values would fix them)"), which one of
those migrations still resolves.

The migration itself is replayed without the enforced rules, so the plan
also checks what the migration does under rules that stay: objects a
`retype` moves into another kind; values a `set_default` or `convert`
writes into a `unique` member; links a `move_links` moves into another
link type (its properties and bounds); and objects whose links the
migration deletes or moves, or whose other end it deletes, pushed further
past a bound than they were.

| Rule in effect | Stored data that breaks | Resolved by |
|---|---|---|
| a `unique` tuple added, or its scope widened | objects of one workspace that share it | fixing the data first, or `acknowledge` with `check: "unique_conflict"` |
| `closed` turned on, or a property removed from a closed type | objects holding properties the type does not declare (`visibility`, `acl` aside), one issue per kind and property; a property is named only to a reader who may read an object holding it, the others of a kind are one issue | `drop_values` of the property (selecting the kind, or the kind a `retype` moves the object from), or `check: "undeclared_property"`; a bare `acknowledge` that keeps a removed property's values does not accept them on a closed type |
| link `properties` added or changed, link `closed` turned on, links moved in by `move_links` | links whose properties do not fit | `delete_links`, or `check: "link_properties"` |
| `card` or `inverse_card` added or tightened, or a kind newly an allowed end | objects above the maximum, or below the minimum | above: `keep_latest` or `delete_links`; either: `check: "card"` |

An acknowledged issue stays in the data, the plan warns with its count, and
the rule binds new writes. Removing or loosening an enforced declaration
breaks nothing, but the change's reasons name it ("drops unique (email) of
person", "opens closed type vendor", "loosens card of owns from 0..2 to
0..5", "lowers min of person.age from 0 to -5") and the plan's risk is at
least `medium` (also "widens items of person.scores from int to float",
"widens person.born from date to string", "makes link property since of
owns optional", "widens link member_of.role from enum to string", "adds
values guest to link member_of.role", "drops pattern of link
member_of.code", "drops max_length 3 of link member_of.code"). A loosening
that reaches a kind through its chain is named on the kind where it starts:
a subtype's override of a stricter inherited or interface definition, a
move to a looser parent, a dropped override ("drops min 0 of person.age"
for a `person` that overrides `party.age`), and a kind that leaves the
scope of a unique tuple its old parent keeps ("takes admin_account out of
unique (email) of account", on the change that moves it). `rename_property` renames the property in the `unique`
tuples of its type and of the subtypes that inherit it; `delete_property`
drops the tuples that name it, with a warning for each one (a tuple that
another one still implies is not a loosening). A plan stored in a proposal
names no undeclared property: its texts say how many objects hold
properties a closed type does not declare (one text per kind and list: a
change's reasons count every holder, `needs_migration` the holders of the
issues no migration resolves, the warnings those an `acknowledge` keeps),
and each reader's view of the proposal names the properties that reader may
read in its samples. The same holds for the stored plan's lock violations
and risk reasons, for the error a failed approval stores and for its
`schema.proposal.fail` audit event (the approver's own error names what
they may read; a stored error says only that the migration's dry run
failed, or that a retype's new id exists, without the ids and values the
approver's error quotes), and for the overridden lock violations a
`schema.change` audit event records. The live texts follow the same rule:
the error of a migration's dry run quotes stored values only to a planner,
proposer or approver who may read every object the migration writes
(otherwise "migration does not validate (its error names objects you may
not read)"), and a retype onto an existing id names both ids only to one
who may read both. A stored plan holds no samples,
neither the issues' nor the changes' (`changes[].sample`): each reader of
an open proposal gets the samples they may read, and a plan names only
objects its planner may read.

Each break must be resolved by a **migration**, given on the change or for
the whole set (`"migrations": [...]`). Selectors you leave out (`kind`,
`property`, `rel`) default to the change's own target.

| migration | resolves |
|---|---|
| `{ "action": "delete_entities" }` | entities of a removed kind |
| `{ "action": "retype", "to": "knowledge" }` | entities of a removed kind; ids become `to:key`, old ids redirect |
| `{ "action": "map_states", "map": { "triaged": "open" }, "default": "open" }` | removed states |
| `{ "action": "set_default", "property": "tier", "value": 1 }` | values that no longer fit; also fills a newly required property |
| `{ "action": "convert" }` | values coerced to the new type (`"3"` becomes 3, scalar becomes list); values it can't convert are dropped and reported |
| `{ "action": "drop_values" }` | values that no longer fit, all values of a removed property, or values a newly closed type does not declare |
| `{ "action": "delete_links" }` | links of a removed relation, links (or link properties) that no longer fit, extra links of a now single-valued relation or beyond a new `card`/`inverse_card` maximum |
| `{ "action": "move_links", "to": "relates_to" }` | links of a removed relation |
| `{ "action": "keep_latest" }` | a relation that becomes single-valued: keeps each source's newest link; above a new `card` or `inverse_card` maximum, the newest links up to it (newest first, a link stays while each object past a maximum that it counts for has room, so one deletion can resolve both bounds) |
| `{ "action": "acknowledge" }` | vocabulary-only breaks (a renamed inverse); in non-strict mode, keeping removed kinds, properties or relations as untyped data |
| `{ "action": "acknowledge", "check": "unique_conflict" }` | stored data a new enforced declaration breaks, for that check only (`unique_conflict`, `undeclared_property`, `link_properties` or `card`); a bare `acknowledge` accepts none of it, and an unknown check is a plan error |

The migration is staged against the new schema during the dry run, so
validation errors show up in the plan. Applying commits the migration's entity
and link edits, entity versions, the schema version and the audit event in one
transaction. Migrated entities record the caller as the actor.

## Transitive and symmetric link types

`symmetric = true` makes a link type read the same both ways (`a tied_with b`
is also `b tied_with a`). `transitive = true` makes it chain: when `a part_of
b` and `b part_of c`, the reasoner derives `a part_of c`. Neither writes
links: the reasoner derives the facts and labels them `derived`
([ASSURANCE.md](ASSURANCE.md)).

```toml
[link_types.region_within]
from = ["sourcing_region"]
to = ["sourcing_region"]
inverse = "region_contains"
transitive = true
```

A transitive link type must be able to chain, so its `to` kinds must overlap
its `from` kinds (or one list is empty):

```text
$ onto schema plan bad-trans.toml
invalid on schema v12 · 0 entities · 0 links in scope
  error link type pages is transitive but its targets [person] can never be its sources [issue]
  risk high: the change set does not validate (1 error): it cannot be applied, and its effects are not shown; conservativity not shown: the change set does not compile
  consequences not computed: the change set does not compile
  shapes: 0 new results, 0 resolved
      the change set does not compile
```

Lint warns about a transitive link type with cardinality `one` (its own
closure breaks it) and a symmetric one whose `from` and `to` differ. Turning
`transitive` on for a link type in use is not breaking, but it changes what
the ontology entails; the plan says how (see the `depends_on` example in
[ASSURANCE.md](ASSURANCE.md#consequences-and-conservativity)).

## Rules

A rule derives a relation or a class from facts. It never writes: what it
derives is labelled with its name and kept out of the stored graph. Rule
names are unique; a layer with the same name replaces the rule. Two forms:

**Chain**: follow relations in order and infer one. A step can be a link
type, an inverse name, `^rel` (the link type read backwards) or a relation
another rule infers.

```toml
[[rules]]
name = "escalation"
chain = ["affects", "owned_by", "managed_by"]
infer = "escalate_to"
```

**when/then**: a body of atoms `[subject, predicate, object]` and one head.

```toml
[[rules]]
name = "critical_exposure"
description = "A service affected by a critical issue is exposed."
when = [["?i", "a", "issue"], ["?i", "prop.priority", "critical"], ["?i", "affects", "?s"]]
then = ["?s", "a", "critical_exposure_service"]
```

| Position | Accepts |
|---|---|
| subject | `?var`, or an entity id (it contains `:`) |
| predicate | `a`; `state`; `prop.<name>` (the property must exist on some object type); a link type (an inverse name or `^rel` is read as the link type with subject and object swapped); a relation some rule derives |
| object of `a` | `?var`, or an object type, interface, or a class some rule's `then` introduces |
| object of `state` and `prop.*` | `?var`, or any TOML scalar (compared as JSON) |
| object of a relation | `?var` or an entity id |
| `then` | `[s, "a", class]` (a derived class: any name `[a-z][a-z0-9_]*`) or `[s, relation, o]` (an existing or new derived relation) |

Every `then` variable must occur in `when`. Rules derive types and
relations, not property values or states. Rules may chain into each other and
recurse; the reasoner runs them to a fixpoint. There is no negation. The plan
of a new rule shows what it would derive today:

```text
$ onto schema plan rule.toml
non-breaking on schema v12 · 0 entities · 0 links in scope
  · add rule critical_exposure (?s a critical_exposure_service <= ?i a issue, ?i prop.priority critical, ?i affects ?s) (0 entities, 0 links)
  risk low
  consequences: +1 derived, -0 removed · conservative
      schema/critical_exposure 1
      + <service:payment-api> a #critical_exposure_service  by schema/critical_exposure from <issue:421> a #issue, <issue:421> prop.priority "critical", <issue:421> affects <service:payment-api>
  shapes: 0 new results, 0 resolved · violates → violates
```

A new rule that derives a new class or relation name is conservative: it adds
nothing stated in the names you already had. The errors name the rule:

```text
error rule probe: then: rules derive types and relations, not property values
error rule probe: when[0]: unknown relation assigned_too
error rule probe: head variable ?q does not occur in when
```

The per-entity rule walk behind `ask`, `context` and `onto show` evaluates
chain rules; the reasoner (`reason.*`) evaluates both forms.

## Shapes

A shape states conditions on the objects of a target, in the style of SHACL.
Validating is a measurement of the graph ([ASSURANCE.md](ASSURANCE.md#shapes)).

```toml
[shapes.production_order_shape]
description = "Every production order makes exactly one part, runs somewhere and has a positive quantity."
target = "production_order"
message = "Production orders need a part, a line or work center, and a quantity."
properties = [
    { path = "makes_part", min_count = 1, max_count = 1, class = "part" },
    { path = "scheduled_on", min_count = 1, message = "Schedule the order on a line or work center." },
    { path = "prop.quantity", min_count = 1, min_value = 1 },
]
```

| Shape field | Meaning |
|---|---|
| `target` | an object type (with its subtypes), an interface, or a derived class (selected when validating with `inferred`) |
| `target_ids` | these entities; a missing or invisible one is a `target_missing` result |
| `target_subjects_of`, `target_objects_of` | the subjects or objects of a relation |
| `severity` | `violation` (default), `warning` or `info` |
| `message` | the default result message |
| `closed`, `ignored_properties` | no properties besides the `prop.*` paths and these |
| `deactivated` | skip this shape (reported as skipped, without making the report undetermined) |
| `properties` | property shapes |

| Property shape field | Meaning |
|---|---|
| `path` | a link type (out), an inverse name or `^rel` (in), a sequence `a.b` (at most 16 steps), `prop.<name>`, `state` or `title` |
| `id` | a stable id for results and feedback (default `<shape>/<index>`) |
| `min_count`, `max_count` | how many values the path reaches |
| `class` | every linked entity is of this kind, a subtype, an implementer of this interface, or (with `inferred`) of this derived class |
| `datatype` | a property type (`string`, `int`, `float`, `bool`, `timestamp`, ...); `date` is a typed declaration and raises the store's writer version ([STORAGE.md](STORAGE.md#upgrades-and-rollbacks)) |
| `in`, `has_value` | allowed values; a value that must be present |
| `pattern`, `min_length`, `max_length` | text constraints (a regular expression of at most 1,024 bytes) |
| `min_value`, `max_value` | numeric bounds |
| `node` | every linked entity conforms to that shape (nesting up to depth 5) |
| `severity`, `message` | override the shape's |

Any other key is kept but not evaluated: validation reports it as skipped,
which makes a report without results `undetermined`. Shapes are merged by
name across layers, checked at compile time (targets, paths, classes and
nested shapes must exist), and edited live with `put_shape` and
`delete_shape`. Renaming an object type or a link type rewrites the shapes
that use it. `onto shapes check <file>` checks definitions without saving
them; `onto shapes induce <kind>` drafts one from the data.

## Locks

A lock keeps a definition from being deleted, renamed or broken by a live
change. Only admins lock and unlock; agents never can, and denied attempts
are audited.

```bash
onto lock object_types vendor --reason "procurement reports read vendor ids"
```

```bash
onto locks
```

```bash
onto unlock object_types vendor
```

Sections: `object_types`, `link_types`, `interfaces`, `rules`, `metrics`,
`action_types`, `shapes` and `properties` (named `<object type>.<property>`).
The definition must exist. A change violates a lock when it deletes or
renames the locked definition (a property lock also by deleting or renaming
its object type, or by a `put_object_type` that drops the property), or when
it changes the locked definition and the change is breaking.

Every violation is in the plan's `locked_violations`, and the plan is not
applicable:

```text
$ onto schema apply drop-vendor.toml
error: conflict: schema change touches locked definitions: object_types/vendor (delete_object_type vendor: deletes the locked definition; locked by local: procurement reports read vendor ids); an admin may pass override_locks
```

`override_locks: true` on the change set is honoured for admins only. An
overridden violation stays in the plan, marked `overridden`, and in the
`schema.change` audit event. Deleting a locked definition with an override
releases the lock; renaming it moves the lock to the new name. Proposal
approval re-plans the change set, so locks guard proposals too, and a
proposal's override is honoured only when both its proposer and its approver
are admins. Lock events are `schema.lock` and `schema.unlock`.

| | Action | CLI | HTTP |
|---|---|---|---|
| list | `schema.locks` | `onto locks` | `POST /v1/call/schema.locks` |
| lock | `schema.lock {section, name, reason}` | `onto lock <section> <name> --reason R` | `POST /v1/call/schema.lock` |
| unlock | `schema.unlock {section, name}` | `onto unlock <section> <name>` | `POST /v1/call/schema.unlock` |

## Versions

- `schema.history {limit?}` lists versions, newest first: version, parent,
  time, actor, source, message, diff summary and migration counts.
- `schema.version {version}` returns one version with its full document,
  changes and diff.
- `schema.as_of {ts | days_ago}` returns the version in force at a point in
  time.
- `schema.diff {from, to?}` compares two versions; `to` defaults to the
  active one.
- `schema.revert {version, migrations?, dry_run?}` makes that version's schema
  active again, as a new version.
- `schema.undo {version, migrations?, dry_run?}` applies the inverse of one
  version on top of the active schema. Definitions changed since are left
  alone.

The `source` of a version is one of:

| source | meaning |
|---|---|
| `config` | first open |
| `import` | the schema files changed |
| `api` | applied directly |
| `proposal` | an approved proposal |
| `revert` | a revert |
| `undo` | an undo |

Restoring a version restores the schema only. Entities deleted by an earlier
migration stay deleted, but their versions remain in `entity.history`.

## Where the schema comes from

`[ontology] schema_mode` decides:

- **`live`** (default): the first open stores the configured schema (built-ins
  plus `extend` files) as version 1. From then on the stored schema is
  authoritative. When the schema files change, the next open imports the
  difference as a new version on top of the live edits. If the import would
  break data, it is skipped and the reason is reported in `schema.status`
  (`import_error`).
- **`config`**: the files are authoritative. Each change to them is recorded
  as a version, and API changes are refused.

`[ontology] extend` lists layers applied in order on top of `schema`:
`builtin:<package>`, TOML files, and `.onto` files in the schema language
([TYPED.md](TYPED.md#the-schema-language-onto)). A `.onto` layer holds
interfaces, object types and link types only. It merges like a TOML layer:
object types field by field, interfaces and link types replaced by name (a
link type keeps the `backing` it had). The base `schema` must be built-in or
TOML: a `.onto` base is refused, because the language has no name or
version.

## Governance

```toml
[governance]
live_edits = true              # accept schema changes through the API at all
apply_roles = ["admin"]        # may apply change sets directly
approve_roles = ["admin"]      # may approve or reject proposals
propose_roles = []             # empty: anyone who can read may propose
required_approvals = 1
allow_self_approval = false
```

Roles are the built-ins (`viewer`, `member`, `agent`, `admin`, `system`) or
any custom name (`schema_admin`, `approver`). Principals with the `agent`
role never apply or approve schema changes, whatever other roles they hold;
they file proposals. Denied attempts are audited as `authorization.denied`.
The ontology builder follows the same rule: `ontology.apply_draft` refuses
agents that ask to apply, and the MCP tool `propose_ontology` only proposes.

## Proposals

The flow is: **propose → review → approve or reject → apply atomically**.

1. **Propose.** Anyone allowed to propose (agents included) files a change
   set with a title and rationale. Invalid change sets are refused with their
   errors. Breaking ones are accepted, and their stored impact report lists
   what they need.
2. **Review.** Reviewers see the diff and impact. If the schema has moved on
   since filing, reading the proposal returns `stale: true` and a `preview`
   planned against the active version. Anyone who can read may comment.
3. **Approve or reject.** Only principals with an `approve_roles` role may
   approve or reject. Agents never can, and neither can the proposer, unless
   `allow_self_approval` is set. With `seen_version`, the approval is refused
   when the schema changed since the reviewer looked.
4. **Apply.** The approval that reaches `required_approvals` applies the
   change set. The schema version (source `proposal`), the migration, the
   proposal marked `applied` with its version, and the audit events all
   commit in one transaction. If the change no longer applies, the proposal
   becomes `failed` with the reason. The proposer can then revise it, which
   reopens it and resets approvals.

Statuses: `open`, `applied`, `rejected`, `failed`, `withdrawn`.

Audit events:

- `schema.proposal.create`, `.comment`, `.approve`, `.reject`, `.withdraw`,
  `.revise`, `.fail`;
- `schema.change`, which carries the proposal id.

Each event records the principal who acted.

```json
{ "title": "Track PR reviews",
  "rationale": "Reviews are mentioned in 12 conversations and 4 decisions",
  "source": "nexc-assistant",
  "changes": [ { "op": "put_link_type", "name": "reviews",
                 "def": { "from": ["person"], "to": ["artifact"], "inverse": "reviewed_by" } } ] }
```

| | Library | gRPC `SchemaService` | HTTP | Action | MCP tool |
|---|---|---|---|---|---|
| propose | `propose_schema(ctx, input)` | `Propose` | `POST /v1/schema/proposals` | `schema.propose` | `propose_schema_change` |
| list | `list_proposals(p, status, limit)` | `ListProposals` | `GET /v1/schema/proposals?status=` | `schema.proposals` | `list_proposals` |
| get | `get_proposal(p, id)` | `GetProposal` | `GET /v1/schema/proposals/{id}` | `schema.proposal` | `get_proposal` |
| approve / reject / comment | `review_proposal(ctx, id, decision, comment, seen_version)` | `Approve` / `Reject` / `Comment` | `POST /v1/schema/proposals/{id}/approve` (`reject`, `comment`) | `schema.approve` / `.reject` / `.comment` | |
| withdraw | `withdraw_proposal(ctx, id)` | `Withdraw` | `POST …/{id}/withdraw` | `schema.withdraw` | |
| revise | `revise_proposal(ctx, id, input)` | `Revise` | `POST …/{id}/revise` | `schema.revise` | |

MCP also offers `get_schema`, `render_schema` (the typed core as text, see
[TYPED.md](TYPED.md#rendering-the-schema-for-people-and-agents)) and
`plan_schema_change`, so an assistant can inspect the schema and dry-run a
change before proposing it. Proposing is
offered even when `[mcp] allow_writes = false`, because a proposal changes
nothing until a person approves it.

From the CLI:

```bash
onto schema propose change.json --title "Runbooks" --rationale "on-call asks for them"
```

```bash
onto schema proposals --status open
```

```bash
onto schema proposal prop_0199f…
```

```bash
onto schema approve prop_0199f… --comment "ok"
```

## Surfaces

| | Library (`Ontology`) | gRPC `onto_intelli.v1.SchemaService` | HTTP | Action |
|---|---|---|---|---|
| active document | `schema()` | `Get {version: 0}` | `GET /v1/schema` | `schema.get` |
| typed core as `.onto` text | `schema_render(&options)` | `Render` | `POST /v1/call/schema.render` | `schema.render` |
| status | `schema_status(p)` | `Status` | `GET /v1/schema/status` | `schema.status` |
| dry run | `schema_plan(p, &set)` | `Plan` | `POST /v1/schema/plan` | `schema.plan` |
| apply | `schema_apply(ctx, set)` | `Apply` | `POST /v1/schema/apply` | `schema.apply` |
| history | `schema_history(p, limit)` | `History` | `GET /v1/schema/history?limit=` | `schema.history` |
| one version | `schema_version_get(p, v)` | `Version` / `Get {version}` | `GET /v1/schema/versions/{v}` | `schema.version` |
| point in time | `schema_as_of(p, ts)` | `AsOf` | `GET /v1/schema/as_of?ts=` | `schema.as_of` |
| diff | `schema_diff(p, from, to)` | `Diff` | `GET /v1/schema/diff?from=&to=` | `schema.diff` |
| revert | `schema_revert(ctx, v, migrations, dry_run)` | `Revert` | `POST /v1/schema/revert` | `schema.revert` |
| undo | `schema_undo(ctx, v, migrations, dry_run)` | `Undo` | `POST /v1/schema/undo` | `schema.undo` |

From the CLI:

```bash
onto schema status
```

```bash
onto schema render --format compact --kind issue
```

```bash
onto schema plan change.json
```

```bash
onto schema apply change.toml
```

```bash
onto schema history
```

```bash
onto schema show 3
```

```bash
onto schema diff 1
```

```bash
onto schema revert 2 --dry-run
```

```bash
onto schema undo 4
```

Change set files can be JSON or TOML (`[[changes]]` tables).
