# The code graph: the seam with lge

`builtin:code-graph` is the vocabulary that local-graph-intelli-engine ("lge") projects a code index
onto. lge indexes source code into its own database: files, symbols, calls and imports, with provenance on
every edge. That graph changes on every commit and reaches millions of nodes, so it stays in lge. The
ontology receives the architecture-level picture only: which components a repository has, and which API
endpoints, tables and message channels each one exposes, calls, reads, writes, publishes to and consumes
from.

This document is the contract for lge: the vocabulary, the id recipe and the export. The design and its
reasons are in [design/TYPED.md](design/TYPED.md) section 10 (decision D9: lge owns code instances,
onto-intelli owns the vocabulary).

**Status: preview, projection 1.** The package's `[pack]` table says `preview = true` and
`projection = 1`. The projection version is the shape of the export described here, not lge's storage
schema version. Names may still change before projection 2. No lge change is part of this phase.

## Opting in

```toml
[ontology]
schema = "builtin:enterprise"
extend = ["builtin:data-catalog", "builtin:code", "builtin:code-graph"]
```

The package needs `builtin:enterprise` (`service` and `repository`). It defines only new names, so it never
redefines a type or relation of another package, and its place after `builtin:code` changes nothing for
them. In a hub, the setting covers every tenant; a per-tenant registry pack is phase 2.

The package uses typed declarations (unique tuples, closed link types, typed link properties), so a store
that holds it refuses writers older than this build (the writer fence, [design/TYPED.md](design/TYPED.md) D8).

## Vocabulary

### Object types

| lge | Kind | Identity (unique tuple) | Properties |
|---|---|---|---|
| one index run | `code_index` | `source` | `source`, `commit` (lower-case hex), `dirty`, `service_depth` (≥ 0), `projection` (≥ 1, required) |
| `Service` (a directory unit) | `code_component` | `(source, path)` | `path` is `Service.root`, relative to the repository root, `.` for the root |
| `ApiEndpoint` (not placeholders) | `api_endpoint` | `(source, http_method, route)` | `http_method` in upper case (`GET`, `ANY` for any method), `route` as lge normalizes it (`/v1/orders/{}`) |
| `DbTable` | `code_table` | `(source, name)` | `name` lower-cased, as lge's id is |
| `Queue` | `message_channel` | `(source, name)` | `name` as the code names it |

Every identity member is required. `source` matches `^[a-z0-9_-]{1,40}$` on every kind. `code_table.name`
matches `^[^A-Z]+$`: the schema's regular expressions have no Unicode case classes, so the exporter must
lower-case non-ASCII letters itself (lge's id already does). `api_endpoint.http_method` matches
`^[A-Z]{1,16}$`: ASCII capitals only, so a wildcard `*` or a method with a hyphen (`M-SEARCH`) is refused.
`code_index.commit` matches `^[0-9a-f]{7,64}$`: lower-case hex, 7 to 64 characters. A value that breaks
one of these patterns fails its whole chunk, so the exporter normalizes it (lower-cases the commit hash)
or skips and reports the object and its edges, as it does for an id the recipe refuses. These two patterns
are still open before projection 1 is frozen ([design/TYPED.md](design/TYPED.md) section 10).

`route` is lge's `ApiEndpoint.route`, the output of `normalize_route`: a segment that is wholly a parameter
(`{id}`, `:id`, `<int:id>`, `[id]`, a template hole such as `${id}`) becomes `{}`; the scheme, host, query
and fragment are dropped; the route has a leading slash and no trailing slash (the root is `/`). A segment
that is only partly a parameter, such as `{id}.json`, stays as written. lge keeps one endpoint node per
method and normalized route, and points `CALLS_API` at it, so routes it merges (`/orders/{id}` in one
service, `/orders/:id` in another) are one `api_endpoint`.

### Link types

| lge | Link type | From → to | Inverse | Properties |
|---|---|---|---|---|
| `DEPENDS_ON` (service to service) | `component_depends_on` | `code_component` → `code_component` | `component_required_by` | provenance |
| `EXPOSES_API` | `exposes_api` | `code_component` → `api_endpoint` | `exposed_by_component` | provenance |
| `CALLS_API` | `calls_api` | `code_component` → `api_endpoint` | `called_by_component` | provenance |
| `READS_FROM` | `reads_table` | `code_component` → `code_table` | `read_by_component` | provenance |
| `WRITES_TO` | `writes_table` | `code_component` → `code_table` | `written_by_component` | provenance |
| `PUBLISHES` | `publishes_to` | `code_component` → `message_channel` | `published_by_component` | provenance |
| `CONSUMES` | `consumes_from` | `code_component` → `message_channel` | `consumed_by_component` | provenance |
| (membership) | `in_code_index` | `code_component`, `api_endpoint`, `code_table`, `message_channel` → `code_index` | `code_index_of` | none (closed) |
| (the index's repository) | `indexes_repository` | `code_index` → `repository` | `indexed_by` | none (closed) |
| not lge: people, deployment connectors | `runs_as` | `code_component` → `service` | `runs_code` | open |

The seven observed link types are lifted by lge from symbols to their component. They are **closed** and
carry lge's provenance as typed link properties:

| Property | Type | |
|---|---|---|
| `confidence` | float, 0 to 1 | required |
| `method` | `static` or `inferred` | required |
| `evidence_file` | string, relative to the repository root | optional |
| `start_line`, `end_line` | int, at least 1 | optional |

Rules of the vocabulary:

- **`source`** is a caller-supplied index name, unique per store, because ids are global. Use the
  repository connector's name, so that `repository:{source}` exists.
- **`component_depends_on`** means "needs code, an endpoint, a table or a queue of the other component".
  lge derives it from imports, inheritance and references as well as calls, and from shared endpoints,
  tables and queues. It is not `dependency = true`, so code cycles stay out of work-item reports.
- **Every edge of one run has the same commit**, so the commit is not a link property: `code_index`
  carries `commit`, `dirty`, `service_depth` and `projection`.
- **lge's `unresolved` edges are never exported.** `method = "unresolved"` is refused.
- **No link type declares a minimum**, because exports arrive in chunks. `in_code_index` and
  `indexes_repository` are single-valued (`cardinality = "one"`): each object is in the one index its
  `source` names.
- **`in_code_index` covers every projected kind**, not only components, so an index lists everything it
  holds (`code_index_of`), and a future connector can find what a new run no longer has.
- **`code_component` is not `service`.** An lge service is a directory; an enterprise `service` is a
  running thing with health states. `code_component -runs_as-> service` links the two, and people or
  deployment connectors write it, never the export.
- **Link names are new**, so they never collide with relations another connector manages (the repository
  connector prunes `depends_on`). Inverse names are checked against every built-in package and pack
  (`read_by` belongs to the data catalog, so the inverse of `reads_table` is `read_by_component`).

Every type and link type carries an `instruction` for agents: who writes it (the export, never by hand,
for everything except `runs_as`, which people or deployment connectors assert) and how to read the
provenance. Agents see the declarations with
`onto schema render --format compact --kind code_component`.

## Ids: the frozen recipe

lge computes every id itself, so the recipe is frozen. Changing what it returns for any input breaks every
store that holds a projection.

1. Take the values of the kind's identity, in the order of the table above (`source` first).
2. Escape each value: `%` → `%25`, `.` → `%2E`, `>` → `%3E`, and each control character (Unicode category
   Cc: U+0000 to U+001F and U+007F to U+009F) → `%XX` for each of its UTF-8 bytes, in upper-case hex.
   Every other character stays as it is, `/`, `{`, `}` and non-ASCII letters included.
3. Join the escaped values with `.`.
4. The id is `{kind}:{joined}`.
5. An id must be at most 256 bytes (UTF-8, after escaping) and must not end with `:`; the engine refuses
   both. `:` is never escaped, so a last identity value that ends with `:` (a channel `events:`, a route
   `/v1/jobs/{id}:`) gives such an id; a `:` anywhere else is kept.
6. The recipe also refuses an empty identity value and a `source` that does not match
   `^[a-z0-9_-]{1,40}$`. The engine refuses that source, and the patterns refuse an empty method or table
   name; an empty component path, route or channel name names nothing, although the engine would store
   it.

The exporter skips and reports any object whose id the recipe refuses, and every edge that touches it.

| Kind | Identity values | Id |
|---|---|---|
| `code_index` | `shop` | `code_index:shop` |
| `code_component` | `shop`, `services/orders` | `code_component:shop.services/orders` |
| `code_component` | `shop`, `.` (the root) | `code_component:shop.%2E` |
| `api_endpoint` | `shop`, `GET`, `/v1/orders/{}` | `api_endpoint:shop.GET./v1/orders/{}` |
| `api_endpoint` | `shop`, `GET`, `/v1/orders/{id}.json` | `api_endpoint:shop.GET./v1/orders/{id}%2Ejson` |
| `api_endpoint` | `shop`, `GET`, `/v1/rates/{from}>{to}.json` | `api_endpoint:shop.GET./v1/rates/{from}%3E{to}%2Ejson` |
| `api_endpoint` | `shop`, `GET`, `/v1/search%20all` | `api_endpoint:shop.GET./v1/search%2520all` |
| `code_table` | `shop`, `public.orders` | `code_table:shop.public%2Eorders` |
| `code_table` | `shop`, `größe` | `code_table:shop.größe` |
| `message_channel` | `shop`, `commandes.reçues` | `message_channel:shop.commandes%2Ereçues` |
| `message_channel` | `shop`, `jobs` + CR LF | `message_channel:shop.jobs%0D%0A` |
| `message_channel` | `shop`, `x` + U+0085 | `message_channel:shop.x%C2%85` |

The reference implementation is `onto_core::code_graph::id(kind, &parts)`; its unit tests pin these
values. It also refuses an unknown kind and the wrong number of identity values, which are exporter bugs
rather than data. The same recipe in Python, which takes the identity values of one of the kinds above:

```python
from __future__ import annotations  # `str | None` and `list[str]` on Python before 3.10

import re
import unicodedata

SOURCE = re.compile(r"[a-z0-9_-]{1,40}")

def escape(part: str) -> str:
    out = []
    for ch in part:
        if ch == "%":
            out.append("%25")
        elif ch == ".":
            out.append("%2E")
        elif ch == ">":
            out.append("%3E")
        elif unicodedata.category(ch) == "Cc":
            out.extend(f"%{b:02X}" for b in ch.encode("utf-8"))
        else:
            out.append(ch)
    return "".join(out)

def object_id(kind: str, parts: list[str]) -> str | None:
    if "" in parts or not SOURCE.fullmatch(parts[0]):
        return None  # skip and report
    oid = kind + ":" + ".".join(escape(p) for p in parts)
    if len(oid.encode("utf-8")) > 256 or oid.endswith(":"):
        return None  # skip and report
    return oid
```

## The export

The export is a JSONL file of engine mutations, one per line.

- **It runs in the process that owns lge's database**, so it reads one consistent index and never races
  another writer of that database.
- **It is complete for its source.** It holds the `code_index` and every component, endpoint, table and
  channel of the index, and every exported edge between them. It is never a diff.
- **It is byte-stable.** The same index gives the same bytes.

### Order

1. The `code_index` upsert.
2. Object upserts, without `links`, sorted by kind and then by id.
3. `{"op":"link",...}` lines, sorted by `from`, then `rel`, then `to`.

Sorting compares bytes (UTF-8), which is code point order.

### Line form

- Keys in a fixed order: an upsert is `op`, `id`, `kind`, `title`, `props`; a link is `op`, `from`, `rel`,
  `to`, `props`.
- The keys inside `props` are sorted. `props` is left out when it is empty (the membership links).
- No whitespace between tokens; non-ASCII characters as raw UTF-8; lines end with `\n`; no blank lines.
- Integers as integers; `confidence` as a number with a decimal point (`1.0`, `0.8`).
- Every property the exporter knows, every time (`"dirty":false` rather than leaving it out), because an
  upsert merges properties into the stored object. An object property it does not know for this run is
  sent as `null`, which removes it: an index of a tree that is not a git checkout sends `"commit":null`, so
  the commit of an earlier run does not stay on `code_index`.
- `title` is free text, not identity. The export uses the source for an index, the last path segment for
  a component (the source for the root), `METHOD route` for an endpoint, and the name for a table or a
  channel.

In Python, `json.dumps(obj, ensure_ascii=False, separators=(",", ":"))` writes this form when `obj` is
built with the keys in that order and `props` is sorted.

These are lines of the test fixture (`crates/onto-core/tests/fixtures/code-graph/shop.jsonl`); a test
deserializes every line of this document that starts with `{"op":` as the engine's `Mutation` and checks
that it is a line of the fixture:

```jsonl
{"op":"upsert","id":"code_index:shop","kind":"code_index","title":"shop","props":{"commit":"4f2c9a1e0b7d3c5a8e6f1b2d4c6a8e0f1a3b5c7d","dirty":false,"projection":1,"service_depth":2,"source":"shop"}}
{"op":"upsert","id":"code_component:shop.services/orders","kind":"code_component","title":"orders","props":{"path":"services/orders","source":"shop"}}
{"op":"link","from":"code_component:shop.services/billing","rel":"calls_api","to":"api_endpoint:shop.GET./v1/orders/{id}%2Ejson","props":{"confidence":0.8,"end_line":14,"evidence_file":"services/billing/client.py","method":"inferred","start_line":12}}
{"op":"link","from":"code_component:shop.services/orders","rel":"in_code_index","to":"code_index:shop"}
```

### Applying it

`onto ingest shop.jsonl --source lge` applies the file in chunks of 500 records. Upserts come before
links and no link type declares a minimum, so any chunk boundary is safe. Each chunk is applied whole or
not at all, and `onto ingest` stops at the first refused chunk: the chunks before it stay applied and the
chunks after it are never sent, which leaves a partial projection. (With `--async`, a refused chunk
counts as a failed job in the ingest stats and the later chunks are still applied.) Applying the same file
again once the cause is fixed completes it.

So `repository:{source}` must exist before the export is applied (the repository connector of the same
name creates it): the `indexes_repository` line needs it, and without it the chunk that holds the line is
refused and the ingest stops there.

The write judge refuses, with a check name ([design/TYPED.md](design/TYPED.md) section 6):

| Refused | Check |
|---|---|
| a second object with the same identity under another id | `unique_conflict` |
| an observed link without `confidence` or `method` | `required_missing` |
| `method = "unresolved"`, `confidence` outside 0..1, a line below 1, `projection` below 1 | `bad_value` |
| a link property the link type does not declare (a `commit` on an edge, any property on a membership link) | `undeclared_property` |

A `source`, `http_method`, `commit` or table `name` that does not match its pattern is refused by the
existing pattern check, which has no check name.

## What is not exported

| lge | Why |
|---|---|
| `File`, `Symbol` | instances below the architecture level; they stay in lge |
| `CALLS`, `IMPORTS`, `INHERITS`, `IMPLEMENTS`, `REFERENCES`, `TESTED_BY`, `CONTAINS` | symbol-level edges; lifted into `component_depends_on` and the other observed link types instead |
| placeholder `ApiEndpoint`s | not a real endpoint yet |
| edges whose method is `unresolved` | no evidence that the target exists |
| objects whose id would be longer than 256 bytes or end with `:`, and their edges | skipped and reported by the exporter |
| `runs_as` | lge cannot see what runs where |

## Pruning

The export is complete, but applying it only adds and updates. Removing what a new run no longer has (a
deleted component, a dropped endpoint, an edge that went away) belongs to the future connector: it can
compare the objects that are `in_code_index` of `code_index:{source}`, and their edges, with the new
export, and delete the difference with ordinary `delete` and `unlink` mutations.
