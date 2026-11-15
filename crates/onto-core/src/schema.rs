//! Dynamic ontology schema: object types, link types, inference rules,
//! shapes and analysis settings, loaded from TOML at runtime and merged in
//! layers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::action_types::ActionType;
use crate::automate::Automation;
use crate::metrics::{DerivedDef, MetricDef};
use crate::quality::Constraints;
use crate::shape_model::Shape;
use crate::{Error, Result};

/// The built-in Enterprise Execution ontology.
pub const ENTERPRISE_SCHEMA: &str = include_str!("../schemas/enterprise.toml");

/// nexc-engine's execution vocabulary: graphs, node types, relation types.
pub const NEXC_EXECUTION_SCHEMA: &str = include_str!("../schemas/nexc-execution.toml");

/// A data estate: data sources, schemas, tables, views, columns, queries and
/// learned facts, written by connectors (layered on enterprise by default).
pub const DATA_CATALOG_SCHEMA: &str = include_str!("../schemas/data-catalog.toml");

/// A repository's packages, their internal dependencies and owners, written
/// by the repository connector (layered after data-catalog by default).
pub const CODE_SCHEMA: &str = include_str!("../schemas/code.toml");

/// The architecture-level projection of a code index that
/// local-graph-intelli-engine writes: components, endpoints, tables and
/// channels, and the edges between them with provenance (a preview,
/// layered after code; see [`crate::code_graph`]).
pub const CODE_GRAPH_SCHEMA: &str = include_str!("../schemas/code-graph.toml");

/// Built-in schema packages, layered with `extend = ["builtin:<name>"]`.
/// The industry packs of [`crate::packs::REGISTRY`] are layers on enterprise.
pub const PACKAGES: &[(&str, &str)] = &[
    ("enterprise", ENTERPRISE_SCHEMA),
    ("nexc-execution", NEXC_EXECUTION_SCHEMA),
    ("data-catalog", DATA_CATALOG_SCHEMA),
    ("code", CODE_SCHEMA),
    ("code-graph", CODE_GRAPH_SCHEMA),
    ("manufacturing", crate::packs::MANUFACTURING_SCHEMA),
    ("supply-chain", crate::packs::SUPPLY_CHAIN_SCHEMA),
    ("retail", crate::packs::RETAIL_SCHEMA),
    ("logistics", crate::packs::LOGISTICS_SCHEMA),
    ("healthcare", crate::packs::HEALTHCARE_SCHEMA),
    ("finance", crate::packs::FINANCE_SCHEMA),
    ("insurance", crate::packs::INSURANCE_SCHEMA),
    ("energy", crate::packs::ENERGY_SCHEMA),
    ("telecom", crate::packs::TELECOM_SCHEMA),
    ("saas", crate::packs::SAAS_SCHEMA),
];

/// The TOML of a built-in package.
pub fn builtin_package(name: &str) -> Result<&'static str> {
    PACKAGES.iter().find(|(n, _)| *n == name).map(|(_, t)| *t).ok_or_else(|| {
        let names: Vec<&str> = PACKAGES.iter().map(|(n, _)| *n).collect();
        Error::Config(format!("unknown built-in schema package '{name}' (available: {})", names.join(", ")))
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropType {
    #[default]
    String,
    Text,
    Int,
    Float,
    Bool,
    Timestamp,
    /// A calendar day written `YYYY-MM-DD`.
    Date,
    Enum,
    List,
    Json,
}

impl PropType {
    /// The name the schema spells this type with (`int`, `date`, ...).
    pub fn name(self) -> &'static str {
        match self {
            PropType::String => "string",
            PropType::Text => "text",
            PropType::Int => "int",
            PropType::Float => "float",
            PropType::Bool => "bool",
            PropType::Timestamp => "timestamp",
            PropType::Date => "date",
            PropType::Enum => "enum",
            PropType::List => "list",
            PropType::Json => "json",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PropertyDef {
    #[serde(rename = "type", default)]
    pub ty: PropType,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub searchable: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Strings must match this regular expression (anchor it with `^…$`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Strings may hold at most this many characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
    /// Smallest allowed number (inclusive): numbers, and each element of a numeric list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// Largest allowed number (inclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Element type of a `list`. Absent: any array, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<PropType>,
}

/// Longest `pattern` accepted, in bytes.
pub const MAX_PATTERN_LEN: usize = 1024;
/// Compiled size a `pattern` may reach (regex-lite's own limit is 10 MiB).
const PATTERN_SIZE_LIMIT: usize = 256 * 1024;
/// Compiled patterns kept at once.
const PATTERN_CACHE: usize = 256;

/// Compiled `pattern`s, shared by every schema. Patterns also come from
/// callers (draft shapes, `shapes.check`), so each one is bounded in length
/// and compiled size, and the cache is emptied when full rather than kept
/// forever: what it holds is bounded and never pinned.
pub(crate) fn pattern_regex(p: &str) -> std::result::Result<std::sync::Arc<regex_lite::Regex>, String> {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};
    static CACHE: LazyLock<Mutex<HashMap<String, Arc<regex_lite::Regex>>>> = LazyLock::new(Default::default);
    if let Some(r) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(p) {
        return Ok(r.clone());
    }
    if p.len() > MAX_PATTERN_LEN {
        return Err(format!("pattern of {} bytes is longer than {MAX_PATTERN_LEN}", p.len()));
    }
    let r = regex_lite::RegexBuilder::new(p)
        .size_limit(PATTERN_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("invalid pattern {p:?}: {e}"))?;
    let r = Arc::new(r);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= PATTERN_CACHE {
        cache.clear();
    }
    cache.insert(p.to_string(), r.clone());
    Ok(r)
}

/// A `min` or `max` bound for messages: plainly (`150`, `0.5`), or in
/// exponent form (`1e300`, `1.5e-7`) when it is so large or so small that
/// plain digits would run to hundreds of characters.
fn fmt_bound(b: f64) -> String {
    let m = b.abs();
    if m != 0.0 && !(1e-6..1e15).contains(&m) { format!("{b:e}") } else { format!("{b}") }
}

impl PropertyDef {
    /// Does `value` fit this definition? `null` always fits (it means unset).
    /// With `items`, a list's elements must each fit the element definition
    /// (`values`, `pattern`, `max_length`, `min` and `max` describe each
    /// element) and none may be `null`.
    pub fn accepts(&self, value: &Value) -> bool {
        self.judge(value, true)
    }

    /// [`accepts`](Self::accepts), with the typed ontology's rules (`date`,
    /// `items`, `min`, `max`) applied when `typed`, or only the checks that
    /// existed before them when not. Nothing is cloned: replays run this
    /// for every value under the graph write lock.
    fn judge(&self, value: &Value, typed: bool) -> bool {
        if value.is_null() {
            return true;
        }
        match self.element_type().filter(|_| typed) {
            Some(items) => {
                value.as_array().is_some_and(|list| list.iter().all(|v| !v.is_null() && self.fits(items, v, true)))
            }
            None => self.fits(self.ty, value, typed),
        }
    }

    /// The element type of a typed list (`items` on a `list`), if any.
    pub fn element_type(&self) -> Option<PropType> {
        self.items.filter(|_| self.ty == PropType::List)
    }

    /// Does a non-null `value` fit type `ty` under this definition's
    /// `values`, `pattern`, `max_length`, and, when `typed`, `min`, `max`
    /// and the calendar-day rule of `date`? Untyped, any value fits a
    /// `date` past the string checks: no rule existed for it before.
    fn fits(&self, ty: PropType, value: &Value, typed: bool) -> bool {
        if let Some(s) = value.as_str() {
            if self.max_length.is_some_and(|m| s.chars().count() > m) {
                return false;
            }
            if let Some(p) = &self.pattern
                && !pattern_regex(p).is_ok_and(|r| r.is_match(s))
            {
                return false;
            }
        }
        if typed && value.is_number() && !self.in_range(value) {
            return false;
        }
        match ty {
            PropType::String | PropType::Text => value.is_string(),
            PropType::Enum => value.as_str().is_some_and(|v| self.values.iter().any(|x| x == v)),
            PropType::Int => value.is_i64() || value.is_u64(),
            PropType::Float => value.is_number(),
            PropType::Bool => value.is_boolean(),
            PropType::Timestamp => value.is_i64() || value.is_string(),
            PropType::Date => !typed || value.as_str().is_some_and(crate::time::is_date),
            PropType::List => value.is_array(),
            PropType::Json => true,
        }
    }

    /// Is the number `value` within `min` and `max`? An integer is compared
    /// exactly, never rounded to `f64`: with the bound itself when it is
    /// integral, otherwise with its ceiling (`min`) or floor (`max`).
    fn in_range(&self, value: &Value) -> bool {
        if self.min.is_none() && self.max.is_none() {
            return true;
        }
        let int = value.as_i64().map(i128::from).or_else(|| value.as_u64().map(i128::from));
        if let Some(i) = int {
            // Float-to-int casts saturate, so a bound beyond i128 still orders correctly.
            return self.min.is_none_or(|m| i >= m.ceil() as i128) && self.max.is_none_or(|m| i <= m.floor() as i128);
        }
        match value.as_f64() {
            Some(f) => self.min.is_none_or(|m| f >= m) && self.max.is_none_or(|m| f <= m),
            None => true,
        }
    }

    /// What [`accepts`](Self::accepts) expects, for error messages: `int`,
    /// `int between 0 and 150`, `list of string`, `date (YYYY-MM-DD)`.
    pub fn expected(&self) -> String {
        match self.element_type() {
            Some(items) => format!("list of {}", self.describe(items)),
            None => self.describe(self.ty),
        }
    }

    /// `ty` with this definition's constraints, in words.
    fn describe(&self, ty: PropType) -> String {
        let mut out = match ty {
            PropType::Enum => format!("one of {}", self.values.join("|")),
            PropType::Date => "date (YYYY-MM-DD)".to_string(),
            other => other.name().to_string(),
        };
        match (self.min.map(fmt_bound), self.max.map(fmt_bound)) {
            (Some(lo), Some(hi)) => out.push_str(&format!(" between {lo} and {hi}")),
            (Some(lo), None) => out.push_str(&format!(" of at least {lo}")),
            (None, Some(hi)) => out.push_str(&format!(" of at most {hi}")),
            (None, None) => {}
        }
        if let Some(p) = &self.pattern {
            out.push_str(&format!(" matching {p}"));
        }
        if let Some(m) = self.max_length {
            out.push_str(&format!(" of at most {m} characters"));
        }
        out
    }

    /// Is `value`, which this definition refuses, refused by a typed-ontology
    /// rule (a range, a list's element type, or `date`) rather than by a
    /// rule that existed before them? Those refusals carry
    /// `[check: bad_value]`; the others keep their text.
    pub fn refused_by_typed_rule(&self, value: &Value) -> bool {
        self.judge(value, false)
    }

    /// Does `value` pass the checks that existed before the typed ontology:
    /// this definition without `min`, `max` and `items`, where a `date`
    /// property keeps its string checks (`pattern`, `max_length`) but not
    /// the calendar-day rule (no check existed for it)? Replays are judged
    /// by these alone (docs/design/TYPED.md D6).
    pub fn accepts_untyped(&self, value: &Value) -> bool {
        self.judge(value, false)
    }

    /// Does this definition use a field added by the typed ontology (`date`,
    /// `items`, `min`, `max`)? Such a schema needs the writer fence (D8).
    pub fn uses_typed_features(&self) -> bool {
        self.ty == PropType::Date || self.items.is_some() || self.min.is_some() || self.max.is_some()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    #[default]
    Thing,
    Actor,
    Container,
    Artifact,
    Knowledge,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ObjectType {
    #[serde(default)]
    pub name: String,
    /// Display name (the name when empty).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `#rrggbb` used by maps and editors.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub color: String,
    /// Icon name for UIs (free-form; unknown names render as a dot).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    #[serde(default)]
    pub category: Category,
    /// Parent type (is-a). Properties and link constraints are inherited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, PropertyDef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    /// States meaning "finished": excluded from open counts and remaining work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminal_states: Vec<String>,
    /// States meaning "something is wrong": candidates in root-cause analysis.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alert_states: Vec<String>,
    /// Interfaces this type implements (polymorphism across types).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub implements: Vec<String>,
    /// Computed properties (aggregations over relations), evaluated on read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub derived: BTreeMap<String, DerivedDef>,
    /// Data-quality rules checked by the quality report.
    #[serde(default, skip_serializing_if = "Constraints::is_empty")]
    pub constraints: Constraints,
    /// The table this type's objects come from (see [`Backing`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backing: Option<Backing>,
    /// Property tuples no two objects of this type (or its subtypes) may
    /// share within a workspace. Enforced, unlike `constraints.unique`,
    /// which the quality report only measures.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unique: Vec<Vec<String>>,
    /// Refuse properties this type (its ancestors and interfaces included)
    /// does not declare.
    #[serde(default, skip_serializing_if = "is_false")]
    pub closed: bool,
    /// Guidance for agents: when to create one, and when not to (at most
    /// [`MAX_INSTRUCTION_CHARS`] characters).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instruction: String,
}

/// The writer version that judges the typed ontology's declarations
/// (docs/design/TYPED.md D8). A store holding a schema that uses them
/// refuses writers older than this.
pub const TYPED_WRITER: i32 = 2;

/// Longest `instruction` on an object type or link type, in characters.
pub const MAX_INSTRUCTION_CHARS: usize = 1000;

/// The engine-defined row-access properties connectors attach. Every
/// closed type accepts them without declaring them (docs/design/TYPED.md
/// section 4.4).
pub const ROW_ACCESS_PROPS: [&str; 2] = ["visibility", "acl"];

/// Default for [`Backing::max_rows`].
pub const DEFAULT_MAX_ROWS: usize = 100_000;

/// Where an object type's objects come from: a table of a connected data
/// source (Palantir: the backing datasource). Each row becomes one object
/// with id `{type}:{key}`, where the key is the values of the `key` columns
/// joined with `.`. Only the key and the mapped columns are ever read, and
/// only when `sync` is on.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Backing {
    /// The connector (and catalog source) the table belongs to.
    pub source: String,
    /// `schema.table`.
    pub table: String,
    /// Primary key columns, in key order.
    pub key: Vec<String>,
    /// Materialize the table's rows as objects of this type.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sync: bool,
    /// Column used as the object title (the key when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Column mapped to the object state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Property → column.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, String>,
    /// Link type (from this type) → foreign key column holding the target's key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, String>,
    /// At most this many rows are synced ([`DEFAULT_MAX_ROWS`] when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<usize>,
}

impl Backing {
    pub fn max_rows(&self) -> usize {
        self.max_rows.unwrap_or(DEFAULT_MAX_ROWS)
    }
}

/// A many-to-many link type backed by a join table: each row links the
/// object keyed by column `from` to the object keyed by column `to`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkBacking {
    pub source: String,
    /// `schema.table`.
    pub table: String,
    /// Column holding the key of the link's source object.
    pub from: String,
    /// Column holding the key of the link's target object.
    pub to: String,
}

/// Append the items of `more` that `list` does not hold yet, in order (an
/// item `more` repeats is appended once). A set keeps it linear, so a large
/// layer merges in linear time.
fn union_into<T: Ord + Clone>(list: &mut Vec<T>, more: Vec<T>) {
    if more.is_empty() {
        return;
    }
    let mut present: BTreeSet<T> = list.iter().cloned().collect();
    for item in more {
        if present.insert(item.clone()) {
            list.push(item);
        }
    }
}

impl ObjectType {
    /// Layer an extension onto this type: properties, interfaces, derived
    /// properties and constraints are added; `unique` tuples are added too,
    /// skipping tuples already present (as `constraints.unique` does), so a
    /// layer never drops an enforced tuple; other non-empty lists replace;
    /// `closed` is set when the layer sets it; a non-empty `instruction`
    /// replaces.
    pub fn merge(&mut self, other: ObjectType) {
        if !other.description.is_empty() {
            self.description = other.description;
        }
        if !other.label.is_empty() {
            self.label = other.label;
        }
        if !other.color.is_empty() {
            self.color = other.color;
        }
        if !other.icon.is_empty() {
            self.icon = other.icon;
        }
        if other.category != Category::Thing {
            self.category = other.category;
        }
        if other.extends.is_some() {
            self.extends = other.extends;
        }
        self.properties.extend(other.properties);
        if !other.states.is_empty() {
            self.states = other.states;
        }
        if !other.terminal_states.is_empty() {
            self.terminal_states = other.terminal_states;
        }
        if !other.alert_states.is_empty() {
            self.alert_states = other.alert_states;
        }
        union_into(&mut self.implements, other.implements);
        self.derived.extend(other.derived);
        self.constraints.merge(&other.constraints);
        if other.backing.is_some() {
            self.backing = other.backing;
        }
        union_into(&mut self.unique, other.unique);
        if other.closed {
            self.closed = true;
        }
        if !other.instruction.is_empty() {
            self.instruction = other.instruction;
        }
    }

    /// Does this type use a field added by the typed ontology (`unique`,
    /// `closed`, `instruction`, or a typed property)?
    pub fn uses_typed_features(&self) -> bool {
        !self.unique.is_empty()
            || self.closed
            || !self.instruction.is_empty()
            || self.properties.values().any(PropertyDef::uses_typed_features)
    }
}

/// A shape shared by several object types: common properties and relations.
/// `kind = "work_item"` in queries matches every implementing type.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InterfaceType {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Properties every implementer has (inherited when not redeclared).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, PropertyDef>,
    /// Relations every implementer must be allowed to use as the source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
}

impl InterfaceType {
    /// Does a property of this interface use a field added by the typed
    /// ontology?
    pub fn uses_typed_features(&self) -> bool {
        self.properties.values().any(PropertyDef::uses_typed_features)
    }
}

/// Business vocabulary: words people use for kinds and relations.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Glossary {
    #[serde(default)]
    pub kinds: BTreeMap<String, String>,
    #[serde(default)]
    pub relations: BTreeMap<String, String>,
    /// Named slices for metrics, e.g. `team = "assigned_to.member_of"`.
    #[serde(default)]
    pub dimensions: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    #[default]
    Many,
    /// At most one outgoing link of this type; linking again replaces it.
    One,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LinkType {
    #[serde(default)]
    pub name: String,
    /// Display name (the name when empty).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Allowed source kinds; empty means any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<String>,
    /// Allowed target kinds; empty means any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inverse: Option<String>,
    #[serde(default)]
    pub cardinality: Cardinality,
    /// Counts as a dependency edge (critical path, cycles, blockers).
    #[serde(default, skip_serializing_if = "is_false")]
    pub dependency: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub symmetric: bool,
    /// `a -r-> b -r-> c` implies `a -r-> c` (evaluated by the reasoner, never stored).
    #[serde(default, skip_serializing_if = "is_false")]
    pub transitive: bool,
    /// Provenance edge (derived_from, generated_by).
    #[serde(default, skip_serializing_if = "is_false")]
    pub provenance: bool,
    /// Relevance weight used when expanding a context graph (0..1].
    #[serde(default = "default_weight")]
    pub weight: f32,
    /// The join table a many-to-many link type comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backing: Option<LinkBacking>,
    /// Typed properties of the link itself (since, role, confidence, ...).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, PropertyDef>,
    /// Refuse link properties this link type does not declare.
    #[serde(default, skip_serializing_if = "is_false")]
    pub closed: bool,
    /// How many links of this type one source may have (for a symmetric
    /// type: how many an object takes part in at either end).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<Card>,
    /// How many links of this type may point at one target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inverse_card: Option<Card>,
    /// Guidance for agents: when to assert this relation (at most
    /// [`MAX_INSTRUCTION_CHARS`] characters).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instruction: String,
}

impl LinkType {
    /// Does this link type use a field added by the typed ontology?
    pub fn uses_typed_features(&self) -> bool {
        !self.properties.is_empty()
            || self.closed
            || self.card.is_some()
            || self.inverse_card.is_some()
            || !self.instruction.is_empty()
    }

    /// Judge the full property map of a link being written (a link write
    /// replaces its properties; docs/design/TYPED.md section 4.5): every
    /// non-null value fits its declaration (`[check: bad_value]`), every
    /// required property is present (`[check: required_missing]`), and a
    /// closed link type refuses undeclared names (`[check:
    /// undeclared_property]`). A link type without `properties` that is not
    /// closed accepts any map, as before.
    pub fn check_props(&self, props: &Map<String, Value>) -> Result<()> {
        let rel = &self.name;
        for (name, value) in props {
            match self.properties.get(name) {
                None if self.closed => {
                    return Err(Error::violation(
                        "undeclared_property",
                        format!("link {rel}.{name} is not declared, and link type {rel} is closed"),
                    ));
                }
                Some(def) if !def.accepts(value) => {
                    return Err(Error::violation(
                        "bad_value",
                        format!("link {rel}.{name} must be {}, got {value}", def.expected()),
                    ));
                }
                _ => {}
            }
        }
        for (name, def) in &self.properties {
            if def.required && props.get(name).is_none_or(Value::is_null) {
                return Err(Error::violation("required_missing", format!("link {rel}.{name} is required")));
            }
        }
        Ok(())
    }
}

/// Bounds on how many links of a type one object may have: `min` and an
/// optional `max`, both inclusive. Written as text everywhere: `"0..1"`,
/// `"1.."` (no maximum), `"2..5"`, or `"1"` (exactly one).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Card {
    pub min: u32,
    pub max: Option<u32>,
}

impl Card {
    /// The spellings [`Card`] accepts, for error messages.
    pub const FORMS: &'static str = r#""0..1", "1..", "2..5" or "1" (exactly one)"#;

    /// `"<min>"` (exactly that many), `"<min>.."` or `"<min>..<max>"`, in
    /// decimal digits. The bounds' consistency is checked by [`Schema::compile`].
    fn parse(s: &str) -> Option<Card> {
        let num = |t: &str| -> Option<u32> {
            if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            t.parse().ok()
        };
        let t = s.trim();
        Some(match t.split_once("..") {
            None => {
                let n = num(t)?;
                Card { min: n, max: Some(n) }
            }
            Some((lo, "")) => Card { min: num(lo)?, max: None },
            Some((lo, hi)) => Card { min: num(lo)?, max: Some(num(hi)?) },
        })
    }

    fn unreadable(s: &str) -> String {
        format!("card {s:?} must be written like {}", Card::FORMS)
    }
}

impl std::fmt::Display for Card {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.max {
            Some(max) if max == self.min => write!(f, "{max}"),
            Some(max) => write!(f, "{}..{max}", self.min),
            None => write!(f, "{}..", self.min),
        }
    }
}

impl std::str::FromStr for Card {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Card::parse(s).ok_or_else(|| Error::invalid(Card::unreadable(s)))
    }
}

impl Serialize for Card {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Card {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Text;
        impl serde::de::Visitor<'_> for Text {
            type Value = Card;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a card written like {}", Card::FORMS)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Card, E> {
                Card::parse(v).ok_or_else(|| E::custom(Card::unreadable(v)))
            }
        }
        d.deserialize_str(Text)
    }
}

impl Default for LinkType {
    fn default() -> Self {
        Self {
            name: String::new(),
            label: String::new(),
            description: String::new(),
            from: Vec::new(),
            to: Vec::new(),
            inverse: None,
            cardinality: Cardinality::Many,
            dependency: false,
            symmetric: false,
            transitive: false,
            provenance: false,
            weight: default_weight(),
            backing: None,
            properties: BTreeMap::new(),
            closed: false,
            card: None,
            inverse_card: None,
            instruction: String::new(),
        }
    }
}

/// A supplied inference rule, in one of two forms.
///
/// Chain form: `chain = ["assigned_to", "member_of"]`, `infer = "handled_by_team"`
/// derives `x handled_by_team z` from `x assigned_to y` and `y member_of z`.
///
/// Horn form: `when` is a list of atoms `[subject, predicate, object]` and
/// `then` one atom; `?name` is a variable. Predicates are `a` (is a kind,
/// interface or derived class), `state`, `prop.<name>`, a relation, or a
/// relation another rule derives. `then` derives a class (`a`) or a relation,
/// never a property value. Rules are assumptions the schema supplies: what they
/// derive is labelled with the rule and never written to the graph.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Rule {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub infer: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub then: Vec<Value>,
}

impl Rule {
    /// Written in the Horn form (`when`/`then`) rather than as a chain.
    pub fn is_horn(&self) -> bool {
        !self.when.is_empty() || !self.then.is_empty()
    }

    /// The relation (chain form) or `a <class>` / relation (Horn form) the rule derives.
    pub fn head_predicate(&self) -> Option<&str> {
        if self.is_horn() { self.then.get(1).and_then(Value::as_str) } else { Some(self.infer.as_str()) }
    }

    /// `handled_by_team = assigned_to > member_of`, or
    /// `?s a high_risk <= ?s a supplier, ?s located_in ?c` for the Horn form.
    pub fn describe(&self) -> String {
        if !self.is_horn() {
            return format!("{} = {}", self.infer, self.chain.join(" > "));
        }
        let atom = |a: &[Value]| -> String {
            a.iter()
                .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let body: Vec<String> = self.when.iter().map(|a| atom(a)).collect();
        format!("{} <= {}", atom(&self.then), body.join(", "))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Analysis {
    #[serde(default)]
    pub root_cause: Vec<String>,
    #[serde(default)]
    pub impact: Vec<String>,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub containment: Vec<String>,
    #[serde(default = "default_estimate")]
    pub estimate_property: String,
}

impl Default for Analysis {
    fn default() -> Self {
        Self {
            root_cause: Vec::new(),
            impact: Vec::new(),
            scope: Vec::new(),
            containment: Vec::new(),
            estimate_property: default_estimate(),
        }
    }
}

/// Traversal direction relative to the stored edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dir {
    Out,
    In,
    Both,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Schema {
    pub name: String,
    pub version: u32,
    pub object_types: BTreeMap<String, ObjectType>,
    pub link_types: BTreeMap<String, LinkType>,
    pub rules: Vec<Rule>,
    pub analysis: Analysis,
    pub interfaces: BTreeMap<String, InterfaceType>,
    pub glossary: Glossary,
    pub metrics: BTreeMap<String, MetricDef>,
    pub action_types: BTreeMap<String, ActionType>,
    /// Conditions on the objects of a target, by name (see [`Shape`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shapes: BTreeMap<String, Shape>,
    /// Change-triggered automations, by name (see [`Automation`]). Readable by
    /// everyone who can read the schema; enablement is state, not schema.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub automations: BTreeMap<String, Automation>,
    /// inverse name -> canonical relation
    #[serde(skip)]
    inverses: BTreeMap<String, String>,
}

/// A schema file layer; every section is optional so files can extend each other.
#[derive(Debug, Default, Deserialize)]
struct SchemaFile {
    name: Option<String>,
    version: Option<u32>,
    #[serde(default)]
    object_types: BTreeMap<String, ObjectType>,
    #[serde(default)]
    link_types: BTreeMap<String, LinkType>,
    #[serde(default)]
    rules: Vec<Rule>,
    analysis: Option<Analysis>,
    #[serde(default)]
    interfaces: BTreeMap<String, InterfaceType>,
    glossary: Option<Glossary>,
    #[serde(default)]
    metrics: BTreeMap<String, MetricDef>,
    #[serde(default)]
    action_types: BTreeMap<String, ActionType>,
    #[serde(default)]
    shapes: BTreeMap<String, Shape>,
    #[serde(default)]
    automations: BTreeMap<String, Automation>,
    /// Package metadata (`[pack]`, see [`crate::packs::PackMeta`]). It
    /// describes the file, never the schema, so it does not change the
    /// schema's name or version.
    #[serde(default)]
    #[allow(dead_code)]
    pack: Option<crate::packs::PackMeta>,
}

/// The typed core of one schema layer: its interfaces, object types and
/// link types. A `.onto` file parses into one ([`crate::dsl::parse`]); a
/// TOML layer's typed core is one too, and both merge through the same
/// rules (docs/design/TYPED.md section 8.3).
#[derive(Clone, Debug, Default, Serialize)]
pub struct Layer {
    /// Interfaces by name; each replaces one of the same name.
    pub interfaces: BTreeMap<String, InterfaceType>,
    /// Object types by name; each merges into one of the same name.
    pub object_types: BTreeMap<String, ObjectType>,
    /// Link types by name; each replaces one of the same name.
    pub link_types: BTreeMap<String, LinkType>,
}

/// The format a [`Layer`] was written in, which decides one merge rule: a
/// link type from a `.onto` layer keeps the previous definition's
/// `backing`, which the language cannot express.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerFormat {
    Toml,
    Onto,
}

/// Does `path` name a schema-language file (`.onto`)?
fn is_onto_path(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("onto"))
}

impl Schema {
    /// Empty schema: everything is allowed in non-strict mode.
    pub fn empty() -> Self {
        Self { name: "empty".into(), version: 1, ..Default::default() }
    }

    /// The built-in Enterprise Execution ontology.
    pub fn enterprise() -> Self {
        Self::from_toml(ENTERPRISE_SCHEMA).expect("built-in schema is valid")
    }

    /// `builtin:enterprise`, `builtin:empty`, `builtin:<package>`, or a path
    /// to a TOML schema file.
    pub fn load(source: &str) -> Result<Self> {
        match source {
            "builtin:enterprise" | "enterprise" => Ok(Self::enterprise()),
            "builtin:empty" | "empty" => Ok(Self::empty()),
            other => match other.strip_prefix("builtin:") {
                Some(name) => Self::from_toml(builtin_package(name)?),
                None => Self::from_file(other),
            },
        }
    }

    /// Layer a built-in package (`nexc-execution`, ...) or a schema file
    /// (TOML, or `.onto`: see [`extend_file`](Self::extend_file)).
    pub fn extend_source(&mut self, source: &str, resolve: impl Fn(&str) -> std::path::PathBuf) -> Result<()> {
        match source.strip_prefix("builtin:") {
            Some(name) => self.extend_toml(builtin_package(name)?),
            None => self.extend_file(resolve(source)),
        }
    }

    /// A base schema from a TOML file. A `.onto` file is refused: the
    /// schema language is for extend layers only, because it has no name or
    /// version (docs/design/TYPED.md section 8).
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if is_onto_path(path) {
            return Err(Error::Config(format!(
                "schema {}: a .onto file is an extend layer, not a base schema (the schema language has no name \
                 or version); load a TOML or built-in base and list the file in [ontology] extend",
                path.display()
            )));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("reading schema {}: {e}", path.display())))?;
        Self::from_toml(&text)
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let mut schema = Self::empty();
        schema.extend_toml(text)?;
        Ok(schema)
    }

    /// Layer another schema file on top: types and relations are added or
    /// replaced by name, rules are appended (or replaced by name), shapes and
    /// automations are replaced by name, `[analysis]` replaces when present.
    /// A `[pack]` table is package metadata and leaves the schema untouched.
    pub fn extend_toml(&mut self, text: &str) -> Result<()> {
        let file: SchemaFile = toml::from_str(text)?;
        if let Some(name) = file.name {
            self.name = name;
        }
        if let Some(version) = file.version {
            self.version = version;
        }
        let core = Layer { interfaces: file.interfaces, object_types: file.object_types, link_types: file.link_types };
        self.extend_layer(core, LayerFormat::Toml);
        for rule in file.rules {
            self.rules.retain(|r| r.name != rule.name);
            self.rules.push(rule);
        }
        if let Some(analysis) = file.analysis {
            self.analysis = analysis;
        }
        if let Some(g) = file.glossary {
            self.glossary.kinds.extend(g.kinds);
            self.glossary.relations.extend(g.relations);
            self.glossary.dimensions.extend(g.dimensions);
        }
        self.metrics.extend(file.metrics);
        self.action_types.extend(file.action_types);
        self.shapes.extend(file.shapes);
        self.automations.extend(file.automations);
        self.compile()
    }

    /// Layer a schema-language text (`.onto`, docs/design/TYPED.md section
    /// 8) on top, then compile. It merges by the rules of a TOML layer:
    /// object types field by field, interfaces and link types last-wins by
    /// name, except that a link type keeps the previous definition's
    /// `backing` when it declares none (the language cannot express one).
    /// Like [`extend_toml`](Self::extend_toml) it mutates before compiling,
    /// so a caller that must not be left half-merged layers on a clone.
    pub fn extend_dsl(&mut self, text: &str) -> Result<()> {
        self.extend_onto(text, "schema language")
    }

    /// [`extend_dsl`](Self::extend_dsl), with diagnostics prefixed by
    /// `origin` (a file path, or "schema language").
    fn extend_onto(&mut self, text: &str, origin: &str) -> Result<()> {
        let layer = crate::dsl::parse(text).map_err(|d| Error::Config(crate::dsl::describe(&d, origin)))?;
        self.extend_layer(layer, LayerFormat::Onto);
        self.compile()
    }

    /// Merge a layer's typed core without compiling: object types field by
    /// field ([`ObjectType::merge`]), interfaces and link types last-wins by
    /// name in every format (the built-in layers depend on replacement). A
    /// link type from a `.onto` layer keeps the previous definition's
    /// `backing` when it has none.
    fn extend_layer(&mut self, layer: Layer, format: LayerFormat) {
        for (name, t) in layer.object_types {
            match self.object_types.get_mut(&name) {
                Some(cur) => cur.merge(t),
                None => {
                    self.object_types.insert(name, t);
                }
            }
        }
        for (name, mut lt) in layer.link_types {
            if format == LayerFormat::Onto && lt.backing.is_none() {
                lt.backing = self.link_types.get(&name).and_then(|prev| prev.backing.clone());
            }
            self.link_types.insert(name, lt);
        }
        self.interfaces.extend(layer.interfaces);
    }

    /// A schema document as JSON (the shape `schema.get` returns and the
    /// live schema API stores), validated.
    pub fn from_json(value: Value) -> Result<Self> {
        let mut schema: Schema =
            serde_json::from_value(value).map_err(|e| Error::Config(format!("schema document: {e}")))?;
        schema.compile()?;
        Ok(schema)
    }

    /// Layer a schema file on top: a `.onto` file in the schema language
    /// ([`extend_dsl`](Self::extend_dsl)), any other path as TOML.
    pub fn extend_file(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("reading schema {}: {e}", path.display())))?;
        if is_onto_path(path) {
            return self.extend_onto(&text, &path.display().to_string());
        }
        self.extend_toml(&text)
    }

    /// Normalize names and validate every cross-reference. Called after any
    /// edit; the first problem found is returned.
    pub fn compile(&mut self) -> Result<()> {
        for (name, ty) in self.object_types.iter_mut() {
            ty.name = name.clone();
        }
        for (name, iface) in self.interfaces.iter_mut() {
            iface.name = name.clone();
        }
        for (name, m) in self.metrics.iter_mut() {
            m.name = name.clone();
        }
        for (name, a) in self.action_types.iter_mut() {
            a.name = name.clone();
        }
        for (name, shape) in self.shapes.iter_mut() {
            shape.normalize(name);
        }
        for name in self.interfaces.keys() {
            if self.object_types.contains_key(name) {
                return Err(Error::Config(format!("interface {name} collides with an object type")));
            }
        }
        self.inverses.clear();
        for (name, lt) in self.link_types.iter_mut() {
            lt.name = name.clone();
            if !(0.0..=1.0).contains(&lt.weight) || lt.weight == 0.0 {
                return Err(Error::Config(format!("link type {name}: weight must be in (0, 1]")));
            }
        }
        for (name, lt) in &self.link_types {
            for kind in lt.from.iter().chain(&lt.to) {
                if !self.is_type_or_interface(kind) {
                    return Err(Error::Config(format!("link type {name} references unknown type {kind}")));
                }
            }
            if lt.transitive && !lt.from.is_empty() && !lt.to.is_empty() && !self.kinds_overlap(&lt.from, &lt.to) {
                return Err(Error::Config(format!(
                    "link type {name} is transitive but its targets [{}] can never be its sources [{}]",
                    lt.to.join(", "),
                    lt.from.join(", ")
                )));
            }
            if let Some(inv) = &lt.inverse {
                if self.link_types.contains_key(inv) {
                    return Err(Error::Config(format!("inverse {inv} of {name} collides with a link type")));
                }
                if let Some(prev) = self.inverses.insert(inv.clone(), name.clone()) {
                    return Err(Error::Config(format!("inverse {inv} declared by both {prev} and {name}")));
                }
            }
        }
        for (name, ty) in &self.object_types {
            if let Some(parent) = &ty.extends
                && !self.object_types.contains_key(parent)
            {
                return Err(Error::Config(format!("type {name} extends unknown type {parent}")));
            }
        }
        let vocab = crate::reason::vocabulary(self);
        for rule in &self.rules {
            if rule.is_horn() {
                if !rule.chain.is_empty() || !rule.infer.is_empty() {
                    return Err(Error::Config(format!(
                        "rule {}: give either chain/infer or when/then, not both",
                        rule.name
                    )));
                }
                // A term the reasoner cannot spell (a head relation named like a
                // keyword) is not a schema error: the reasoner refuses the rule
                // and reports it, as it does for a chain rule's `infer`.
                if let Err(crate::reason::CompileError::Invalid(e)) = crate::reason::compile_rule(self, &vocab, rule) {
                    return Err(Error::Config(format!("rule {}: {e}", rule.name)));
                }
                continue;
            }
            if rule.chain.is_empty() {
                return Err(Error::Config(format!("rule {} has an empty chain", rule.name)));
            }
            if rule.infer.is_empty() {
                return Err(Error::Config(format!("rule {}: a chain needs infer (the derived relation)", rule.name)));
            }
            for step in &rule.chain {
                // A step may name a relation another rule derives.
                let derived = vocab.relations.contains(step.strip_prefix('^').unwrap_or(step));
                if self.resolve_rel(step).is_none() && !derived {
                    return Err(Error::Config(format!("rule {} uses unknown relation {step}", rule.name)));
                }
            }
        }
        for (name, shape) in &self.shapes {
            shape
                .validate(self, &vocab.classes, &vocab.relations)
                .map_err(|e| Error::Config(format!("shape {name}: {e}")))?;
        }
        self.check_interfaces()?;
        for (word, kind) in &self.glossary.kinds {
            if !self.is_type_or_interface(kind) {
                return Err(Error::Config(format!("glossary maps '{word}' to unknown type {kind}")));
            }
        }
        for (word, rel) in &self.glossary.relations {
            if self.resolve_rel(rel).is_none() {
                return Err(Error::Config(format!("glossary maps '{word}' to unknown relation {rel}")));
            }
        }
        for ty in self.object_types.values() {
            for (prop, def) in &ty.properties {
                if let Some(p) = &def.pattern {
                    pattern_regex(p).map_err(|e| Error::Config(format!("{}.{prop}: {e}", ty.name)))?;
                }
            }
            for (prop, d) in &ty.derived {
                d.validate(self).map_err(|e| Error::Config(format!("{}.derived.{prop}: {e}", ty.name)))?;
            }
            for rel in &ty.constraints.required_links {
                if self.resolve_rel(rel).is_none() {
                    return Err(Error::Config(format!("{}.constraints: unknown relation {rel}", ty.name)));
                }
            }
        }
        for m in self.metrics.values() {
            m.validate(self).map_err(|e| Error::Config(format!("metric {}: {e}", m.name)))?;
        }
        for a in self.action_types.values() {
            a.validate(self).map_err(|e| Error::Config(format!("action type {}: {e}", a.name)))?;
        }
        // Structure and references only: limits are enforced where a change
        // is applied or proposed, so a stored schema always opens.
        for (name, a) in &self.automations {
            a.validate(name, self).map_err(|e| Error::Config(format!("automation {name}: {e}")))?;
        }
        self.check_backings()?;
        self.check_typed()
    }

    /// The typed ontology's declarations (docs/design/TYPED.md sections 3
    /// to 5). Every rule here applies to a field added by that work only, so
    /// a schema that compiled before it still compiles (D7): an enum without
    /// values, for example, stays a lint finding.
    fn check_typed(&self) -> Result<()> {
        for ty in self.object_types.values() {
            for (prop, def) in &ty.properties {
                check_typed_property(def).map_err(|e| Error::Config(format!("{}.{prop}: {e}", ty.name)))?;
            }
            check_instruction(&ty.instruction).map_err(|e| Error::Config(format!("type {}: {e}", ty.name)))?;
            self.check_unique(ty)?;
        }
        for iface in self.interfaces.values() {
            for (prop, def) in &iface.properties {
                check_typed_property(def)
                    .map_err(|e| Error::Config(format!("interface {}.{prop}: {e}", iface.name)))?;
            }
        }
        for lt in self.link_types.values() {
            self.check_link_declarations(lt).map_err(|e| Error::Config(format!("link type {}: {e}", lt.name)))?;
        }
        Ok(())
    }

    /// `unique` tuples of `ty`: non-empty, no repeated member, each member a
    /// property of the type with a comparable type (in every subtype, which
    /// the tuple also covers), and no subtype synced from a table (one
    /// duplicate source row would fail its whole sync chunk on every crawl).
    fn check_unique(&self, ty: &ObjectType) -> Result<()> {
        if ty.unique.is_empty() {
            return Ok(());
        }
        let what = |t: &[String]| format!("type {}: unique ({})", ty.name, t.join(", "));
        let scope = self.concrete_kinds(&ty.name);
        if let Some(synced) =
            scope.iter().find(|k| self.object_types.get(*k).and_then(|t| t.backing.as_ref()).is_some_and(|b| b.sync))
        {
            let whose = if *synced == ty.name { "it is".to_string() } else { format!("its subtype {synced} is") };
            return Err(Error::Config(format!(
                "type {}: unique is not allowed because {whose} synced from a table (backing.sync)",
                ty.name
            )));
        }
        for tuple in &ty.unique {
            if tuple.is_empty() {
                return Err(Error::Config(format!("type {}: a unique tuple needs at least one property", ty.name)));
            }
            for (i, member) in tuple.iter().enumerate() {
                if tuple[..i].contains(member) {
                    return Err(Error::Config(format!("{}: {member} is listed twice", what(tuple))));
                }
                for kind in &scope {
                    let Some(def) = self.prop_def(kind, member) else {
                        return Err(Error::Config(format!("{}: {member} is not a property of {kind}", what(tuple))));
                    };
                    if !UNIQUE_MEMBER_TYPES.contains(&def.ty) {
                        return Err(Error::Config(format!(
                            "{}: {kind}.{member} is {}, but unique members must be one of {}",
                            what(tuple),
                            def.ty.name(),
                            UNIQUE_MEMBER_TYPES.iter().map(|t| t.name()).collect::<Vec<_>>().join(", ")
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Link properties, `card`, `inverse_card` and `instruction` of `lt`
    /// (docs/design/TYPED.md section 4.5). Every rule applies to a field the
    /// typed ontology added (D7).
    fn check_link_declarations(&self, lt: &LinkType) -> std::result::Result<(), String> {
        for (prop, def) in &lt.properties {
            check_typed_property(def).map_err(|e| format!("properties.{prop}: {e}"))?;
            if let Some(p) = &def.pattern {
                pattern_regex(p).map_err(|e| format!("properties.{prop}: {e}"))?;
            }
        }
        check_instruction(&lt.instruction)?;
        if lt.symmetric && lt.inverse_card.is_some() {
            return Err("a symmetric link type takes card only, not inverse_card".into());
        }
        let backed = lt.backing.is_some()
            || self.object_types.values().any(|t| t.backing.as_ref().is_some_and(|b| b.links.contains_key(&lt.name)));
        // A minimum needs the list it counts at to be non-empty: `from` for
        // `card`, `to` for `inverse_card`. A symmetric `card` counts the
        // links an object takes part in at either end, so its minimum holds
        // the kinds of both lists, and a synced kind in either refuses it.
        let (card_ends, card_end): (Vec<&String>, &str) = if lt.symmetric {
            (lt.from.iter().chain(&lt.to).collect(), "an end kind")
        } else {
            (lt.from.iter().collect(), "a from kind")
        };
        let bounds = [
            ("card", lt.card, &lt.from, "from", card_ends, card_end),
            ("inverse_card", lt.inverse_card, &lt.to, "to", lt.to.iter().collect(), "a to kind"),
        ];
        for (field, card, list, list_name, ends, end) in bounds {
            let Some(card) = card else { continue };
            if let Some(max) = card.max {
                if max < 1 {
                    return Err(format!("{field} {card}: the maximum must be at least 1"));
                }
                if card.min > max {
                    return Err(format!("{field} {card}: the minimum is above the maximum"));
                }
            }
            if backed {
                return Err(format!(
                    "{field} {card}: a link type that a backing writes declares neither card nor inverse_card \
                     (sync adds those links on a later pass, and a maximum would fail a sync chunk)"
                ));
            }
            if card.min > 0 {
                if list.is_empty() {
                    return Err(format!("{field} {card}: a minimum above 0 needs a non-empty {list_name}"));
                }
                if let Some(synced) = self.synced_end_kind(&ends) {
                    return Err(format!(
                        "{field} {card}: a minimum above 0 is not allowed because {synced}, {end}, is synced \
                         from a table (backing.sync creates its objects without the link)"
                    ));
                }
            }
        }
        if lt.cardinality == Cardinality::One
            && let Some(card) = lt.card
        {
            if card.max.is_some_and(|m| m > 1) {
                return Err(format!("card {card}: with cardinality = \"one\" the maximum must be absent or 1"));
            }
            if card.min > 1 {
                return Err(format!("card {card}: with cardinality = \"one\" the minimum must be at most 1"));
            }
        }
        Ok(())
    }

    /// The first object type synced from a table (`backing.sync`) that is
    /// one of `ends`, or a subtype or implementer of one: a link-count
    /// minimum may not hold its objects, which sync creates without links.
    fn synced_end_kind(&self, ends: &[&String]) -> Option<&str> {
        self.object_types
            .values()
            .filter(|t| t.backing.as_ref().is_some_and(|b| b.sync))
            .find(|t| ends.iter().any(|e| self.kind_is(&t.name, e)))
            .map(|t| t.name.as_str())
    }

    /// Backed properties must be properties of the type, backed links must
    /// be link types the type may use as the source.
    fn check_backings(&self) -> Result<()> {
        for ty in self.object_types.values() {
            let Some(b) = &ty.backing else { continue };
            let what = format!("{}.backing", ty.name);
            if b.source.is_empty() || b.table.is_empty() {
                return Err(Error::Config(format!("{what}: needs a source and a table")));
            }
            if b.key.is_empty() || b.key.iter().any(|k| k.is_empty()) {
                return Err(Error::Config(format!("{what}: needs at least one key column")));
            }
            for prop in b.properties.keys() {
                if self.prop_def(&ty.name, prop).is_none() {
                    return Err(Error::Config(format!("{what}: {prop} is not a property of {}", ty.name)));
                }
            }
            for rel in b.links.keys() {
                let Some(lt) = self.link_types.get(rel) else {
                    return Err(Error::Config(format!("{what}: unknown link type {rel}")));
                };
                if !lt.from.is_empty() && !lt.from.iter().any(|k| self.kind_is(&ty.name, k)) {
                    return Err(Error::Config(format!("{what}: {} may not use link type {rel}", ty.name)));
                }
            }
        }
        for lt in self.link_types.values() {
            if let Some(b) = &lt.backing
                && [&b.source, &b.table, &b.from, &b.to].iter().any(|v| v.is_empty())
            {
                return Err(Error::Config(format!("link type {}.backing: needs source, table, from and to", lt.name)));
            }
        }
        Ok(())
    }

    fn check_interfaces(&self) -> Result<()> {
        for ty in self.object_types.values() {
            for iname in &ty.implements {
                let Some(iface) = self.interfaces.get(iname) else {
                    return Err(Error::Config(format!("type {} implements unknown interface {iname}", ty.name)));
                };
                for (prop, def) in &iface.properties {
                    if let Some(own) = self.own_prop_def(&ty.name, prop)
                        && own.ty != def.ty
                    {
                        return Err(Error::Config(format!(
                            "type {} declares {prop} as {:?} but interface {iname} requires {:?}",
                            ty.name, own.ty, def.ty
                        )));
                    }
                }
                for rel in &iface.links {
                    let Some((base, _)) = self.resolve_rel(rel) else {
                        return Err(Error::Config(format!("interface {iname} requires unknown relation {rel}")));
                    };
                    let lt = &self.link_types[&base];
                    if !lt.from.is_empty() && !lt.from.iter().any(|k| self.kind_is(&ty.name, k)) {
                        return Err(Error::Config(format!(
                            "type {} implements {iname} but may not use relation {base}",
                            ty.name
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Can some object be both of a kind in `a` and of a kind in `b`?
    fn kinds_overlap(&self, a: &[String], b: &[String]) -> bool {
        a.iter().any(|x| {
            b.iter().any(|y| {
                x == y
                    || self.kind_is(x, y)
                    || self.kind_is(y, x)
                    || self.object_types.keys().any(|k| self.kind_is(k, x) && self.kind_is(k, y))
            })
        })
    }

    pub fn is_interface(&self, name: &str) -> bool {
        self.interfaces.contains_key(name)
    }

    pub fn is_type_or_interface(&self, name: &str) -> bool {
        self.object_types.contains_key(name) || self.interfaces.contains_key(name)
    }

    /// Map a word from a question to a kind or interface: exact names,
    /// glossary synonyms and simple plurals ("tickets" → issue, "people" → person).
    pub fn canonical_kind(&self, word: &str) -> Option<String> {
        let w = word.trim().to_lowercase().replace([' ', '-'], "_");
        let lookup = |c: &str| -> Option<String> {
            if self.is_type_or_interface(c) {
                return Some(c.to_string());
            }
            self.glossary.kinds.get(c).cloned()
        };
        if let Some(k) = lookup(&w) {
            return Some(k);
        }
        let mut stems = Vec::new();
        if let Some(s) = w.strip_suffix("ies") {
            stems.push(format!("{s}y"));
        }
        if let Some(s) = w.strip_suffix("es") {
            stems.push(s.to_string());
        }
        if let Some(s) = w.strip_suffix('s') {
            stems.push(s.to_string());
        }
        stems.iter().find_map(|s| lookup(s))
    }

    /// Map a word to a relation via names, inverses and the glossary.
    pub fn canonical_rel(&self, word: &str) -> Option<String> {
        let w = word.trim().to_lowercase();
        if self.resolve_rel(&w).is_some() {
            return Some(w);
        }
        self.glossary.relations.get(&w).or_else(|| self.glossary.relations.get(w.trim_end_matches('s'))).cloned()
    }

    /// Concrete object types matching a kind or interface name.
    pub fn concrete_kinds(&self, name: &str) -> Vec<String> {
        self.object_types.keys().filter(|k| self.kind_is(k, name)).cloned().collect()
    }

    pub fn object_type(&self, kind: &str) -> Option<&ObjectType> {
        self.object_types.get(kind)
    }

    pub fn link_type(&self, rel: &str) -> Option<&LinkType> {
        self.link_types.get(rel)
    }

    /// Resolve a relation name to (canonical relation, direction).
    /// Accepts canonical names, declared inverse names and `^rel`.
    pub fn resolve_rel(&self, name: &str) -> Option<(String, Dir)> {
        if let Some(base) = name.strip_prefix('^') {
            return self
                .link_types
                .get(base)
                .map(|lt| (base.to_string(), if lt.symmetric { Dir::Both } else { Dir::In }));
        }
        if let Some(lt) = self.link_types.get(name) {
            return Some((name.to_string(), if lt.symmetric { Dir::Both } else { Dir::Out }));
        }
        self.inverses.get(name).map(|base| (base.clone(), Dir::In))
    }

    /// Like [`resolve_rel`](Self::resolve_rel) but undeclared names are taken
    /// literally, so non-strict graphs with ad-hoc relations stay traversable.
    pub fn resolve_rel_lenient(&self, name: &str) -> (String, Dir) {
        self.resolve_rel(name).unwrap_or_else(|| match name.strip_prefix('^') {
            Some(base) => (base.to_string(), Dir::In),
            None => (name.to_string(), Dir::Out),
        })
    }

    /// Name of a relation as seen when walking it in `dir`.
    pub fn display_rel(&self, base: &str, dir: Dir) -> String {
        match dir {
            Dir::Out | Dir::Both => base.to_string(),
            Dir::In => match self.link_types.get(base) {
                Some(lt) if lt.symmetric => base.to_string(),
                Some(LinkType { inverse: Some(inv), .. }) => inv.clone(),
                _ => format!("^{base}"),
            },
        }
    }

    pub fn weight(&self, base: &str) -> f32 {
        self.link_types.get(base).map(|lt| lt.weight).unwrap_or(0.5)
    }

    pub fn is_dependency(&self, base: &str) -> bool {
        self.link_types.get(base).is_some_and(|lt| lt.dependency)
    }

    pub fn dependency_rels(&self) -> Vec<String> {
        self.link_types.values().filter(|lt| lt.dependency).map(|lt| lt.name.clone()).collect()
    }

    /// Does this schema use any declaration the typed ontology added: a
    /// `date` property (or shape datatype), `items`, `min` or `max`; an
    /// object type's `unique`, `closed` or `instruction`; a link type's
    /// `properties`, `closed`, `card`, `inverse_card` or `instruction`? A
    /// build before them would write unjudged and drop them from the stored
    /// schema on its next commit, so storing such a schema raises the
    /// writer fence ([`min_writer`](Self::min_writer)).
    pub fn uses_typed_features(&self) -> bool {
        self.object_types.values().any(ObjectType::uses_typed_features)
            || self.interfaces.values().any(InterfaceType::uses_typed_features)
            || self.link_types.values().any(LinkType::uses_typed_features)
            || self.shapes.values().any(Shape::uses_typed_features)
    }

    /// The writer version a store holding this schema must require
    /// (`head.min_writer`): [`TYPED_WRITER`] when it
    /// [uses typed features](Self::uses_typed_features), else `None`.
    pub fn min_writer(&self) -> Option<i32> {
        self.uses_typed_features().then_some(TYPED_WRITER)
    }

    /// Are changes to entities of `kind` recorded in the change feed? True for
    /// every graph kind today; the hook that will leave out Records-stored
    /// types until field masks exist (docs/design/EVENTS.md, A.1).
    pub fn captures(&self, _kind: &str) -> bool {
        true
    }

    /// Is `kind` the same as, a subtype of, or an implementer of `ancestor`
    /// (an object type or an interface)?
    pub fn kind_is(&self, kind: &str, ancestor: &str) -> bool {
        let mut cur = Some(kind);
        let mut hops = 0;
        while let Some(k) = cur {
            if k == ancestor {
                return true;
            }
            let ty = self.object_types.get(k);
            if ty.is_some_and(|t| t.implements.iter().any(|i| i == ancestor)) {
                return true;
            }
            hops += 1;
            if hops > 16 {
                break;
            }
            cur = ty.and_then(|t| t.extends.as_deref());
        }
        false
    }

    /// Property definition from the type, its ancestors, then its interfaces.
    pub fn prop_def(&self, kind: &str, prop: &str) -> Option<&PropertyDef> {
        self.own_prop_def(kind, prop).or_else(|| {
            self.type_chain(kind)
                .iter()
                .flat_map(|t| t.implements.iter())
                .filter_map(|i| self.interfaces.get(i))
                .find_map(|i| i.properties.get(prop))
        })
    }

    fn own_prop_def(&self, kind: &str, prop: &str) -> Option<&PropertyDef> {
        self.type_chain(kind).into_iter().find_map(|t| t.properties.get(prop))
    }

    /// The type followed by its `extends` ancestors.
    pub fn type_chain(&self, kind: &str) -> Vec<&ObjectType> {
        let mut out = Vec::new();
        let mut cur = self.object_types.get(kind);
        while let Some(t) = cur {
            if out.len() > 16 {
                break;
            }
            out.push(t);
            cur = t.extends.as_deref().and_then(|p| self.object_types.get(p));
        }
        out
    }

    /// Derived property definitions for a kind (including ancestors).
    pub fn derived_defs(&self, kind: &str) -> Vec<(&String, &DerivedDef)> {
        let mut seen = std::collections::BTreeSet::new();
        self.type_chain(kind).into_iter().flat_map(|t| t.derived.iter()).filter(|(k, _)| seen.insert(*k)).collect()
    }

    /// Constraints for a kind, merged over ancestors.
    pub fn constraints(&self, kind: &str) -> Constraints {
        let mut c = Constraints::default();
        for t in self.type_chain(kind).into_iter().rev() {
            c.merge(&t.constraints);
        }
        c
    }

    pub fn category(&self, kind: &str) -> Category {
        self.object_types.get(kind).map(|t| t.category).unwrap_or_default()
    }

    /// Not in a terminal state (no state counts as open).
    pub fn is_open(&self, kind: &str, state: Option<&str>) -> bool {
        match (self.object_types.get(kind), state) {
            (Some(ty), Some(s)) => !ty.terminal_states.iter().any(|t| t == s),
            _ => true,
        }
    }

    pub fn is_alert(&self, kind: &str, state: Option<&str>) -> bool {
        match (self.object_types.get(kind), state) {
            (Some(ty), Some(s)) => ty.alert_states.iter().any(|t| t == s),
            _ => false,
        }
    }

    /// Check a write's input: the kind (under `strict`), the state, every
    /// non-null property value, on a closed kind every property name, and on
    /// create the required properties. A value refused by a typed-ontology
    /// rule carries `[check: bad_value]`, an undeclared property of a closed
    /// kind `[check: undeclared_property]`. Connector sync pre-validates its
    /// rows with it; the engine judges only what a write changes (D3), with
    /// [`check_kind_and_state`](Self::check_kind_and_state),
    /// [`check_known`](Self::check_known),
    /// [`judge_value`](Self::judge_value) and the required checks.
    pub fn validate_entity(
        &self,
        kind: &str,
        state: Option<&str>,
        props: &Map<String, Value>,
        creating: bool,
        strict: bool,
    ) -> Result<()> {
        self.check_kind_and_state(kind, state, strict)?;
        for (name, value) in props {
            if value.is_null() {
                continue;
            }
            self.check_known(kind, name, strict)?;
            self.judge_value(kind, name, value, false)?;
        }
        if creating {
            self.check_required(kind, props)?;
        }
        Ok(())
    }

    /// The first check of a write's input, kept exactly as it was before the
    /// typed ontology: an unknown kind is refused under `strict`; a state
    /// must be one of the kind's states when it declares any. The engine
    /// then judges the input's properties one by one once the write is
    /// merged ([`check_known`](Self::check_known), then
    /// [`judge_value`](Self::judge_value) when the write changes the value;
    /// docs/design/TYPED.md D3).
    pub fn check_kind_and_state(&self, kind: &str, state: Option<&str>, strict: bool) -> Result<()> {
        let Some(ty) = self.object_types.get(kind) else {
            return if strict {
                Err(Error::invalid(format!("unknown entity kind '{kind}' (strict schema)")))
            } else {
                Ok(())
            };
        };
        if let Some(s) = state
            && !ty.states.is_empty()
            && !ty.states.iter().any(|x| x == s)
        {
            return Err(Error::invalid(format!(
                "state '{s}' is not valid for {kind}; expected one of: {}",
                ty.states.join(", ")
            )));
        }
        Ok(())
    }

    /// Under `strict`, a property the kind does not declare is refused,
    /// whether or not the write changes its value (the check older than the
    /// typed ontology, with its text).
    pub fn check_known(&self, kind: &str, name: &str, strict: bool) -> Result<()> {
        if strict && self.prop_def(kind, name).is_none() {
            return Err(Error::invalid(format!("unknown property {kind}.{name} (strict schema)")));
        }
        Ok(())
    }

    /// Judge a non-null value that a write sets or changes on `kind`
    /// (docs/design/TYPED.md D3). It must fit its definition: a refusal by a
    /// rule older than the typed ontology keeps its text, one by a range, an
    /// element type or `date` carries `[check: bad_value]`. On a
    /// [closed](Self::is_closed) kind a property that neither the type, its
    /// ancestors nor its interfaces declare is refused with `[check:
    /// undeclared_property]`, except the row-access properties
    /// ([`ROW_ACCESS_PROPS`]). A replay (D6) is judged by the older rules
    /// alone.
    pub fn judge_value(&self, kind: &str, name: &str, value: &Value, replay: bool) -> Result<()> {
        let Some(def) = self.prop_def(kind, name) else {
            if !replay && !ROW_ACCESS_PROPS.contains(&name) && self.is_closed(kind) {
                return Err(Error::violation(
                    "undeclared_property",
                    format!("{kind}.{name} is not declared, and {kind} is closed"),
                ));
            }
            return Ok(());
        };
        let fits = if replay { def.accepts_untyped(value) } else { def.accepts(value) };
        if fits {
            return Ok(());
        }
        let msg = format!("{kind}.{name} must be {}, got {value}", def.expected());
        Err(if def.refused_by_typed_rule(value) { Error::violation("bad_value", msg) } else { Error::invalid(msg) })
    }

    /// Is `kind` closed: does it or an ancestor declare `closed`
    /// (docs/design/TYPED.md section 4.4)?
    pub fn is_closed(&self, kind: &str) -> bool {
        self.type_chain(kind).iter().any(|t| t.closed)
    }

    /// An object a write creates holds every required property of its kind
    /// (the check older than the typed ontology, with its text).
    pub fn check_required(&self, kind: &str, props: &Map<String, Value>) -> Result<()> {
        for (name, def) in self.all_props(kind) {
            if def.required && props.get(name).is_none_or(Value::is_null) {
                return Err(Error::invalid(format!("{kind}.{name} is required")));
            }
        }
        Ok(())
    }

    /// An update keeps every required property the object held `before`
    /// (docs/design/TYPED.md section 4.6), however `after` lost it: a
    /// `null`, a patch `unset` or a `replace` that omits it. Refused with
    /// `[check: required_removed]`. An object that already lacked one can
    /// still be written (D3).
    pub fn check_required_kept(
        &self,
        kind: &str,
        before: &Map<String, Value>,
        after: &Map<String, Value>,
    ) -> Result<()> {
        let held = |props: &Map<String, Value>, name: &str| props.get(name).is_some_and(|v| !v.is_null());
        for (name, def) in self.all_props(kind) {
            if def.required && held(before, name) && !held(after, name) {
                return Err(Error::violation(
                    "required_removed",
                    format!("{kind}.{name} is required, so this write may not remove it"),
                ));
            }
        }
        Ok(())
    }

    /// Every property definition that applies to a kind (type, ancestors, interfaces).
    pub fn all_props(&self, kind: &str) -> Vec<(&String, &PropertyDef)> {
        let mut seen = std::collections::BTreeSet::new();
        let chain = self.type_chain(kind);
        let own = chain.iter().flat_map(|t| t.properties.iter());
        let ifaces = chain
            .iter()
            .flat_map(|t| t.implements.iter())
            .filter_map(|i| self.interfaces.get(i))
            .flat_map(|i| i.properties.iter());
        own.chain(ifaces).filter(|(k, _)| seen.insert(*k)).collect()
    }

    pub fn validate_link(&self, from_kind: &str, base: &str, to_kind: &str, strict: bool) -> Result<()> {
        let Some(lt) = self.link_types.get(base) else {
            return if strict {
                Err(Error::invalid(format!("unknown relation '{base}' (strict schema)")))
            } else {
                Ok(())
            };
        };
        let allowed = |list: &[String], kind: &str| list.is_empty() || list.iter().any(|k| self.kind_is(kind, k));
        let fits = allowed(&lt.from, from_kind) && allowed(&lt.to, to_kind);
        let fits_reversed = lt.symmetric && allowed(&lt.from, to_kind) && allowed(&lt.to, from_kind);
        if fits || fits_reversed {
            Ok(())
        } else {
            Err(Error::invalid(format!(
                "{from_kind} -{base}-> {to_kind} is not allowed (from: [{}], to: [{}])",
                lt.from.join(", "),
                lt.to.join(", ")
            )))
        }
    }

    /// Compact, stable description for LLM system prompts. Stable text keeps
    /// provider-side prompt caches warm across requests.
    pub fn summary(&self) -> String {
        let mut out = String::from("Types: ");
        let types: Vec<String> = self
            .object_types
            .values()
            .map(|t| if t.states.is_empty() { t.name.clone() } else { format!("{}[{}]", t.name, t.states.join("|")) })
            .collect();
        out.push_str(&types.join(", "));
        out.push_str("\nRelations (inverse in parentheses): ");
        let rels: Vec<String> = self
            .link_types
            .values()
            .map(|lt| match &lt.inverse {
                Some(inv) => format!("{}({inv})", lt.name),
                None => lt.name.clone(),
            })
            .collect();
        out.push_str(&rels.join(", "));
        if !self.rules.is_empty() {
            out.push_str("\nDerived: ");
            let rules: Vec<String> = self
                .rules
                .iter()
                .map(|r| if r.is_horn() { r.describe() } else { format!("{}={}", r.infer, r.chain.join(">")) })
                .collect();
            out.push_str(&rules.join(", "));
        }
        out
    }

    /// Human-readable schema listing for `onto schema`.
    pub fn describe(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "{} v{}", self.name, self.version);
        let _ = writeln!(out, "\nObject types:");
        for t in self.object_types.values() {
            let _ = write!(out, "  {:<13} {:?}", t.name, t.category);
            if !t.states.is_empty() {
                let _ = write!(out, "  states: {}", t.states.join(" → "));
            }
            if let Some(b) = &t.backing {
                let _ = write!(out, "  backed by {}:{}", b.source, b.table);
                if b.sync {
                    let _ = write!(out, " (synced)");
                }
            }
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "\nLink types:");
        for lt in self.link_types.values() {
            let side = |v: &[String]| if v.is_empty() { "*".to_string() } else { v.join("|") };
            let _ = write!(out, "  {} -{}-> {}", side(&lt.from), lt.name, side(&lt.to));
            if let Some(inv) = &lt.inverse {
                let _ = write!(out, "   (inverse: {inv})");
            }
            if lt.dependency {
                let _ = write!(out, "   [dependency]");
            }
            if lt.transitive {
                let _ = write!(out, "   [transitive]");
            }
            if lt.symmetric {
                let _ = write!(out, "   [symmetric]");
            }
            if let Some(b) = &lt.backing {
                let _ = write!(out, "   backed by {}:{}", b.source, b.table);
            }
            let _ = writeln!(out);
        }
        if !self.rules.is_empty() {
            let _ = writeln!(out, "\nRules:");
            for r in &self.rules {
                let _ = writeln!(out, "  {}", r.describe());
            }
        }
        if !self.interfaces.is_empty() {
            let _ = writeln!(out, "\nInterfaces:");
            for i in self.interfaces.values() {
                let _ = writeln!(out, "  {:<15} implemented by {}", i.name, self.concrete_kinds(&i.name).join(", "));
            }
        }
        if !self.action_types.is_empty() {
            let _ = writeln!(out, "\nAction types:");
            for a in self.action_types.values() {
                let params: Vec<String> = a.parameters.keys().cloned().collect();
                let _ = writeln!(out, "  {:<15} ({}) risk {:?}", a.name, params.join(", "), a.risk);
            }
        }
        if !self.shapes.is_empty() {
            let _ = writeln!(out, "\nShapes:");
            for (name, sh) in &self.shapes {
                let target = sh.target.as_deref().unwrap_or("(ids or relation)");
                let n = sh.properties.len();
                let _ =
                    writeln!(out, "  {name:<24} {target}, {n} property {}", if n == 1 { "shape" } else { "shapes" });
            }
        }
        if !self.metrics.is_empty() {
            let _ = writeln!(out, "\nMetrics:");
            for m in self.metrics.values() {
                let _ = writeln!(out, "  {:<24} {:?} {}", m.name, m.measure, m.kind.as_deref().unwrap_or(""));
            }
        }
        out
    }
}

/// Property types a `unique` tuple member may have.
const UNIQUE_MEMBER_TYPES: &[PropType] = &[
    PropType::String,
    PropType::Text,
    PropType::Int,
    PropType::Bool,
    PropType::Enum,
    PropType::Date,
    PropType::Timestamp,
];

/// Element types a typed list (`items`) may have.
const ITEM_TYPES: &[PropType] = &[
    PropType::String,
    PropType::Text,
    PropType::Int,
    PropType::Float,
    PropType::Bool,
    PropType::Timestamp,
    PropType::Date,
    PropType::Enum,
];

/// `min`, `max` and `items` of one property definition. Silent on every
/// other field, so definitions that compiled before them still compile.
fn check_typed_property(def: &PropertyDef) -> std::result::Result<(), String> {
    if let Some(items) = def.items {
        if def.ty != PropType::List {
            return Err(format!("items is allowed on a list only, not on {}", def.ty.name()));
        }
        if !ITEM_TYPES.contains(&items) {
            return Err(format!("items may not be {} (a list holds scalar elements)", items.name()));
        }
        if items == PropType::Enum && def.values.is_empty() {
            return Err("items = \"enum\" needs values".into());
        }
    }
    if def.min.is_none() && def.max.is_none() {
        return Ok(());
    }
    let numeric = |t: PropType| matches!(t, PropType::Int | PropType::Float);
    let fits = numeric(def.ty) || def.element_type().is_some_and(numeric);
    if !fits {
        let shown = match def.element_type() {
            Some(items) => format!("list of {}", items.name()),
            None => def.ty.name().to_string(),
        };
        return Err(format!("min and max are allowed on int, float and a list of int or float, not on {shown}"));
    }
    for (name, bound) in [("min", def.min), ("max", def.max)] {
        if bound.is_some_and(|b| !b.is_finite()) {
            return Err(format!("{name} must be a finite number"));
        }
    }
    if let (Some(lo), Some(hi)) = (def.min, def.max)
        && lo > hi
    {
        return Err(format!("min {} is above max {}", fmt_bound(lo), fmt_bound(hi)));
    }
    Ok(())
}

/// An `instruction` holds at most [`MAX_INSTRUCTION_CHARS`] characters.
fn check_instruction(text: &str) -> std::result::Result<(), String> {
    let n = text.chars().count();
    if n > MAX_INSTRUCTION_CHARS {
        return Err(format!("instruction has {n} characters, more than {MAX_INSTRUCTION_CHARS}"));
    }
    Ok(())
}

fn default_weight() -> f32 {
    1.0
}

fn default_estimate() -> String {
    "estimate".into()
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builtin_schema_loads_and_resolves_inverses() {
        let s = Schema::enterprise();
        assert!(s.object_types.contains_key("issue"));
        assert_eq!(s.resolve_rel("owned_by"), Some(("owns".into(), Dir::In)));
        assert_eq!(s.resolve_rel("^owns"), Some(("owns".into(), Dir::In)));
        assert_eq!(s.resolve_rel("owns"), Some(("owns".into(), Dir::Out)));
        assert_eq!(s.resolve_rel("relates_to"), Some(("relates_to".into(), Dir::Both)));
        assert_eq!(s.display_rel("assigned_to", Dir::In), "works_on");
        assert!(s.is_dependency("blocked_by"));
        assert!(!s.is_open("task", Some("done")));
        assert!(s.is_alert("deployment", Some("failed")));
    }

    #[test]
    fn validates_states_props_and_links() {
        let s = Schema::enterprise();
        let mut props = Map::new();
        props.insert("priority".into(), json!("urgent"));
        assert!(s.validate_entity("issue", Some("open"), &props, true, false).is_err());
        props.insert("priority".into(), json!("high"));
        assert!(s.validate_entity("issue", Some("open"), &props, true, false).is_ok());
        assert!(s.validate_entity("issue", Some("sleeping"), &Map::new(), true, false).is_err());
        assert!(s.validate_entity("spaceship", None, &Map::new(), true, false).is_ok());
        assert!(s.validate_entity("spaceship", None, &Map::new(), true, true).is_err());
        assert!(s.validate_link("issue", "assigned_to", "person", false).is_ok());
        assert!(s.validate_link("person", "assigned_to", "issue", false).is_err());
    }

    #[test]
    fn extension_layers_add_types_and_relations() {
        let mut s = Schema::enterprise();
        s.extend_toml(
            r#"
            [object_types.incident]
            extends = "issue"
            properties.sev = { type = "int" }
            [link_types.pages]
            from = ["incident"]
            to = ["person"]
            inverse = "paged_by"
            "#,
        )
        .unwrap();
        assert!(s.kind_is("incident", "issue"));
        assert!(s.prop_def("incident", "priority").is_some());
        assert!(s.validate_link("incident", "assigned_to", "person", true).is_ok());
        assert_eq!(s.resolve_rel("paged_by"), Some(("pages".into(), Dir::In)));
    }

    #[test]
    fn interfaces_glossary_and_extensions_validate() {
        let s = Schema::enterprise();
        assert!(s.kind_is("task", "work_item"));
        assert!(s.kind_is("issue", "work_item"));
        assert!(!s.kind_is("person", "work_item"));
        assert!(s.prop_def("task", "priority").is_some(), "interface properties are inherited");
        assert_eq!(s.canonical_kind("tickets").as_deref(), Some("issue"));
        assert_eq!(s.canonical_kind("People").as_deref(), Some("person"));
        assert_eq!(s.canonical_kind("work items").as_deref(), Some("work_item"));
        assert_eq!(s.canonical_rel("owner").as_deref(), Some("owned_by"));
        assert!(s.concrete_kinds("work_item").contains(&"milestone".to_string()));
        let bad = Schema::from_toml("[object_types.a]\nimplements = ['nope']\n").unwrap_err();
        assert!(bad.to_string().contains("unknown interface"));
        let mut s2 = Schema::enterprise();
        let err = s2
            .extend_toml("[object_types.bug]\nimplements = ['work_item']\nproperties.priority = { type = 'int' }\n")
            .unwrap_err();
        assert!(err.to_string().contains("interface work_item requires"));
    }

    #[test]
    fn backings_round_trip_merge_and_validate() {
        let text = r#"
            [object_types.order]
            properties.amount = { type = "float" }
            states = ["placed", "paid"]
            backing = { source = "wh", table = "sales.orders", key = ["id"], sync = true, state = "status", properties = { amount = "amount" }, links = { customer = "customer_id" } }
            [object_types.customer]
            backing = { source = "wh", table = "sales.customers", key = ["id"] }
            [object_types.tag]
            [link_types.customer]
            from = ["order"]
            to = ["customer"]
            inverse = "orders"
            cardinality = "one"
            [link_types.tags]
            from = ["order"]
            to = ["tag"]
            backing = { source = "wh", table = "sales.order_tags", from = "order_id", to = "tag_id" }
        "#;
        let s = Schema::from_toml(text).unwrap();
        let b = s.object_types["order"].backing.clone().unwrap();
        assert!(b.sync);
        assert_eq!(b.max_rows(), DEFAULT_MAX_ROWS);
        assert_eq!(b.links["customer"], "customer_id");
        assert_eq!(s.link_types["tags"].backing.as_ref().unwrap().to, "tag_id");
        assert!(s.describe().contains("backed by wh:sales.orders (synced)"));

        // JSON round trip (the live schema stores documents as JSON).
        let doc = serde_json::to_value(&s).unwrap();
        assert_eq!(
            doc["object_types"]["customer"]["backing"],
            json!({ "source": "wh", "table": "sales.customers", "key": ["id"] })
        );
        assert!(doc["object_types"]["tag"].get("backing").is_none(), "unbacked types stay as they were");
        let back = Schema::from_json(doc).unwrap();
        assert_eq!(back.object_types["order"].backing, Some(b.clone()));

        // A later layer replaces the backing; one without keeps it.
        let mut layered = s.clone();
        layered.extend_toml("[object_types.order]\ndescription = \"Orders\"\n").unwrap();
        assert_eq!(layered.object_types["order"].backing, Some(b));
        layered
            .extend_toml("[object_types.order]\nbacking = { source = \"wh2\", table = \"s.o\", key = [\"id\"] }\n")
            .unwrap();
        assert_eq!(layered.object_types["order"].backing.as_ref().unwrap().source, "wh2");

        let broken = |edit: &dyn Fn(&mut Backing)| {
            let mut s = Schema::from_toml(text).unwrap();
            edit(s.object_types.get_mut("order").unwrap().backing.as_mut().unwrap());
            s.compile().unwrap_err().to_string()
        };
        assert!(
            broken(&|b| {
                b.properties.insert("nope".into(), "x".into());
            })
            .contains("nope is not a property")
        );
        assert!(
            broken(&|b| {
                b.links.insert("tags_of".into(), "x".into());
            })
            .contains("unknown link type")
        );
        assert!(broken(&|b| b.key.clear()).contains("key column"));
        let mut wrong_side = Schema::from_toml(text).unwrap();
        wrong_side
            .object_types
            .get_mut("customer")
            .unwrap()
            .backing
            .as_mut()
            .unwrap()
            .links
            .insert("customer".into(), "x".into());
        assert!(wrong_side.compile().unwrap_err().to_string().contains("may not use link type customer"));
    }

    #[test]
    fn rejects_bad_rules() {
        let err = Schema::from_toml("[[rules]]\nname='x'\nchain=['nope']\ninfer='y'").unwrap_err();
        assert!(err.to_string().contains("unknown relation"));
    }

    fn with_rule(rule: &str) -> Result<Schema> {
        let mut s = Schema::enterprise();
        s.extend_toml(&format!("[[rules]]\n{rule}"))?;
        Ok(s)
    }

    #[test]
    fn horn_rules_validate() {
        let s = with_rule(
            r#"name = "urgent"
            description = "Triaged high-priority issues are urgent."
            when = [["?i", "a", "issue"], ["?i", "state", "triaged"], ["?i", "prop.priority", "high"], ["?i", "owned_by", "?t"]]
            then = ["?i", "a", "urgent_issue"]"#,
        )
        .unwrap();
        let r = s.rules.iter().find(|r| r.name == "urgent").unwrap();
        assert!(r.is_horn());
        assert!(r.describe().starts_with("?i a urgent_issue <= ?i a issue"), "{}", r.describe());
        // A later rule may use the derived class and the chain rules' relations.
        let mut s2 = s.clone();
        s2.extend_toml(
            "[[rules]]\nname = 'on_call'\nwhen = [['?i', 'a', 'urgent_issue'], ['?i', 'handled_by_team', '?t']]\nthen = ['?t', 'a', 'on_call_team']\n",
        )
        .unwrap();
        // Chain steps may name a derived relation.
        s2.extend_toml("[[rules]]\nname = 'team_scope'\nchain = ['handled_by_team', 'owns']\ninfer = 'team_scope'\n")
            .unwrap();
        // JSON round trip keeps the Horn form and leaves chain rules as they were.
        let doc = serde_json::to_value(&s2).unwrap();
        let chain = doc["rules"].as_array().unwrap().iter().find(|r| r["name"] == "responsible_team").unwrap();
        assert!(chain.get("when").is_none() && chain["chain"].is_array());
        Schema::from_json(doc).unwrap();

        let err = |rule: &str| with_rule(rule).unwrap_err().to_string();
        let e = err("name = 'r'\nwhen = [['?x', 'located_in', '?c']]\nthen = ['?x', 'a', 'risky']");
        assert!(e.contains("rule r:") && e.contains("unknown relation located_in"), "{e}");
        let e = err("name = 'r'\nwhen = [['?x', 'a', 'issue']]\nthen = ['?x', 'handled_by_team', '?y']");
        assert!(e.contains("head variable ?y does not occur in when"), "{e}");
        let e = err("name = 'r'\nwhen = [['?x', 'a', 'issue']]\nthen = ['?x', 'state', 'urgent']");
        assert!(e.contains("rules derive types and relations, not property values"), "{e}");
        let e = err("name = 'r'\nwhen = [['?x', 'a', 'spaceship']]\nthen = ['?x', 'a', 'risky']");
        assert!(e.contains("unknown class spaceship"), "{e}");
        let e = err("name = 'r'\nwhen = [['?x', 'prop.warp', 9]]\nthen = ['?x', 'a', 'risky']");
        assert!(e.contains("unknown property warp"), "{e}");
        let e =
            err("name = 'r'\nchain = ['owns']\ninfer = 'x'\nwhen = [['?x', 'a', 'issue']]\nthen = ['?x', 'a', 'y']");
        assert!(e.contains("not both"), "{e}");
        let e = err("name = 'r'\nwhen = [['?x', 'a', 'issue']]\nthen = ['?x', 'a', 'Bad Class']");
        assert!(e.contains("must match"), "{e}");
        let e = err("name = 'r'\nwhen = [['?x', 'a']]\nthen = ['?x', 'a', 'y']");
        assert!(e.contains("three parts"), "{e}");
        let e = err("name = 'r'\nchain = ['owns']");
        assert!(e.contains("needs infer"), "{e}");
    }

    #[test]
    fn transitive_link_types_must_chain() {
        let s = Schema::from_toml(
            "[object_types.a]\n[object_types.b]\nextends = 'a'\n[link_types.r]\nfrom = ['a']\nto = ['b']\ntransitive = true\n",
        )
        .unwrap();
        assert!(s.link_types["r"].transitive);
        assert!(s.describe().contains("[transitive]"));
        let err = Schema::from_toml(
            "[object_types.a]\n[object_types.b]\n[link_types.r]\nfrom = ['a']\nto = ['b']\ntransitive = true\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("is transitive"), "{err}");
        // Not transitive: not serialized, so existing documents keep their bytes.
        let doc = serde_json::to_value(Schema::enterprise()).unwrap();
        assert!(doc["link_types"]["owns"].get("transitive").is_none());
        assert!(doc.get("shapes").is_none());
    }

    #[test]
    fn pack_tables_leave_name_and_version_alone() {
        let mut s = Schema::enterprise();
        let (name, version) = (s.name.clone(), s.version);
        s.extend_toml(
            "[pack]\nid = 'supply'\ntitle = 'Supply chain'\nversion = '1.2.0'\nname = 'other'\n[object_types.supplier]\n",
        )
        .unwrap();
        assert_eq!((s.name.as_str(), s.version), (name.as_str(), version));
        assert!(s.object_types.contains_key("supplier"));
    }

    #[test]
    fn pack_tables_with_an_untyped_preview_or_projection_still_extend() {
        // Before `[pack] preview` and `projection` existed, a layer could
        // carry either key with any value; such a layer still loads.
        let mut s = Schema::enterprise();
        s.extend_toml(
            "[pack]\nid = 'supply'\ntitle = 'Supply chain'\nversion = '1.2.0'\npreview = 'beta'\nprojection = '1'\n[object_types.supplier]\n",
        )
        .unwrap();
        assert!(s.object_types.contains_key("supplier"));
    }

    #[test]
    fn shapes_merge_and_validate() {
        let mut s = Schema::enterprise();
        s.extend_toml(
            r#"
            [shapes.issue_shape]
            target = "issue"
            message = "Issues need an owner project."
            properties = [
                { path = "belongs_to", min_count = 1, class = "project" },
                { path = "prop.priority", in = ["low", "high"], id = "prio" },
                { path = "assigned_to.member_of", max_count = 3, severity = "warning" },
            ]
            "#,
        )
        .unwrap();
        let sh = &s.shapes["issue_shape"];
        assert_eq!(sh.properties[0].id, "issue_shape/0");
        assert_eq!(sh.properties[1].id, "prio");
        assert_eq!(sh.properties[2].severity, Some(crate::shape_model::ShapeSeverity::Warning));
        // A later layer replaces a shape by name.
        s.extend_toml("[shapes.issue_shape]\ntarget = 'task'\n").unwrap();
        assert!(s.shapes["issue_shape"].properties.is_empty());
        let back = Schema::from_json(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back.shapes, s.shapes);

        let bad = |text: &str| Schema::enterprise().extend_toml(text).unwrap_err().to_string();
        assert!(bad("[shapes.x]\ntarget = 'spaceship'\n").contains("shape x: unknown target spaceship"));
        assert!(bad("[shapes.x]\ntarget_subjects_of = 'nope'\n").contains("unknown relation nope"));
        assert!(bad("[shapes.x]\nproperties = [{ path = 'owns.nope' }]\n").contains("unknown relation nope"));
        assert!(bad("[shapes.x]\nproperties = [{ path = 'prop.nope' }]\n").contains("unknown property nope"));
        assert!(bad("[shapes.x]\nproperties = [{ path = 'owns', node = 'y' }]\n").contains("unknown shape y"));
        assert!(bad("[shapes.x]\nproperties = [{ path = 'title', pattern = '(' }]\n").contains("invalid pattern"));
    }

    #[test]
    fn cards_read_and_print_as_text() {
        for (text, min, max) in [("0..1", 0, Some(1)), ("1..", 1, None), ("2..5", 2, Some(5)), ("1", 1, Some(1))] {
            let c: Card = text.parse().unwrap();
            assert_eq!(c, Card { min, max }, "{text}");
            assert_eq!(c.to_string(), text);
            assert_eq!(serde_json::to_value(c).unwrap(), json!(text));
            assert_eq!(serde_json::from_value::<Card>(json!(text)).unwrap(), c);
        }
        assert_eq!(" 3..3 ".parse::<Card>().unwrap().to_string(), "3", "an exact count prints as one number");
        for bad in ["", "..", "..5", "a..b", "-1..2", "1...", "1..2..3", "1.5", "99999999999"] {
            let e = bad.parse::<Card>().unwrap_err().to_string();
            assert!(e.contains("must be written like"), "{bad}: {e}");
        }
        let e = serde_json::from_value::<Card>(json!(1)).unwrap_err().to_string();
        assert!(e.contains("a card written like"), "{e}");
        // A link type's bounds round-trip through TOML and JSON.
        let s = Schema::from_toml(
            "[object_types.a]\n[link_types.r]\nfrom = ['a']\nto = ['a']\ncard = '0..1'\ninverse_card = '1..'\n",
        )
        .unwrap();
        assert_eq!(s.link_types["r"].card, Some(Card { min: 0, max: Some(1) }));
        let doc = serde_json::to_value(&s).unwrap();
        assert_eq!(
            (doc["link_types"]["r"]["card"].clone(), doc["link_types"]["r"]["inverse_card"].clone()),
            (json!("0..1"), json!("1.."))
        );
        assert_eq!(Schema::from_json(doc).unwrap().link_types["r"].inverse_card, Some(Card { min: 1, max: None }));
    }

    fn prop(toml_def: &str) -> PropertyDef {
        toml::from_str(toml_def).unwrap()
    }

    #[test]
    fn dates_are_exact_calendar_days() {
        let d = prop("type = 'date'");
        assert!(d.accepts(&json!("2024-02-29")));
        for bad in
            [json!("2023-02-29"), json!("2026-1-05"), json!("2026-10-17T00:00:00Z"), json!(1_792_238_400_000_i64)]
        {
            assert!(!d.accepts(&bad), "{bad}");
        }
        assert!(d.accepts(&Value::Null));
        assert_eq!(d.expected(), "date (YYYY-MM-DD)");
    }

    #[test]
    fn ranges_compare_integers_exactly() {
        let age = prop("type = 'int'\nmin = 0\nmax = 150");
        assert_eq!(age.expected(), "int between 0 and 150");
        assert!(age.accepts(&json!(0)) && age.accepts(&json!(150)));
        assert!(!age.accepts(&json!(-1)) && !age.accepts(&json!(151)));
        // `1` and `1.0` are the same bound.
        assert_eq!(prop("type = 'int'\nmin = 1.0"), prop("type = 'int'\nmin = 1"));
        // A fractional bound compares an integer with its ceiling or floor.
        let half = prop("type = 'int'\nmin = 0.5\nmax = 2.5");
        assert!(
            !half.accepts(&json!(0)) && half.accepts(&json!(1)) && half.accepts(&json!(2)) && !half.accepts(&json!(3))
        );
        // Large integers are never rounded to f64: 2^53 + 1 is above a bound of 2^53.
        let big = prop("type = 'int'\nmax = 9007199254740992.0");
        assert!(big.accepts(&json!(9_007_199_254_740_992_i64)));
        assert!(!big.accepts(&json!(9_007_199_254_740_993_i64)));
        let top = prop("type = 'int'\nmin = 9223372036854775807.0");
        assert!(!top.accepts(&json!(i64::MAX)), "2^63 - 1 is below the bound 2^63");
        assert!(top.accepts(&json!(u64::MAX)));
        let huge = prop("type = 'int'\nmax = 1e300");
        assert!(huge.accepts(&json!(u64::MAX)) && huge.accepts(&json!(i64::MIN)));
        // Extreme bounds read in exponent form, not as hundreds of digits.
        assert_eq!(huge.expected(), "int of at most 1e300");
        assert_eq!(prop("type = 'float'\nmin = -1e300\nmax = 1.5e-7").expected(), "float between -1e300 and 1.5e-7");
        assert_eq!(top.expected(), "int of at least 9.223372036854776e18");
        assert_eq!(prop("type = 'float'\nmin = 0\nmax = 0.000001").expected(), "float between 0 and 0.000001");
        assert_eq!(prop("type = 'int'\nmax = 999999999999999").expected(), "int of at most 999999999999999");
        let float = prop("type = 'float'\nmin = -1.5");
        assert_eq!(float.expected(), "float of at least -1.5");
        assert!(float.accepts(&json!(-1.5)) && float.accepts(&json!(3)) && !float.accepts(&json!(-1.6)));
        assert_eq!(prop("type = 'int'\nmax = 9").expected(), "int of at most 9");
        // Without a range, a plain int still reads as before.
        assert_eq!(prop("type = 'int'").expected(), "int");
    }

    #[test]
    fn typed_lists_judge_every_element() {
        let tags = prop("type = 'list'\nitems = 'string'\nmax_length = 3\npattern = '^[a-z]+$'");
        assert_eq!(tags.expected(), "list of string matching ^[a-z]+$ of at most 3 characters");
        assert!(tags.accepts(&json!([])) && tags.accepts(&json!(["ab", "cde"])));
        assert!(!tags.accepts(&json!(["abcd"])) && !tags.accepts(&json!(["AB"])) && !tags.accepts(&json!([1])));
        assert!(!tags.accepts(&json!(["ab", null])), "a null element is refused");
        assert!(!tags.accepts(&json!("ab")), "a typed list is a list");
        let scores = prop("type = 'list'\nitems = 'int'\nmin = 1\nmax = 5");
        assert_eq!(scores.expected(), "list of int between 1 and 5");
        assert!(scores.accepts(&json!([1, 5])) && !scores.accepts(&json!([0])) && !scores.accepts(&json!([2.5])));
        let levels = prop("type = 'list'\nitems = 'enum'\nvalues = ['low', 'high']");
        assert_eq!(levels.expected(), "list of one of low|high");
        assert!(levels.accepts(&json!(["low"])) && !levels.accepts(&json!(["mid"])));
        let days = prop("type = 'list'\nitems = 'date'");
        assert!(days.accepts(&json!(["2026-10-17"])) && !days.accepts(&json!(["2026-13-01"])));
        // Without items a list is unchecked, as before.
        let any = prop("type = 'list'");
        assert!(any.accepts(&json!([null, 1, "x", [2]])));
        assert_eq!(any.expected(), "list");
    }

    #[test]
    fn replays_skip_the_typed_value_rules_but_keep_the_older_ones() {
        let s = Schema::from_toml(
            "[object_types.a]\nstates = ['on']\nproperties.n = { type = 'int', min = 0, required = true }\n\
             properties.d = { type = 'date' }\nproperties.xs = { type = 'list', items = 'string' }\n\
             properties.e = { type = 'enum', values = ['x'] }\n",
        )
        .unwrap();
        let props = |v: Value| v.as_object().cloned().unwrap();
        // What the engine runs on each value a replay writes (judge_upsert
        // with replay set): judge_value, by the rules older than the typed
        // ontology alone (D6).
        let replayed = |v: Value| -> Result<()> {
            props(v).iter().try_for_each(|(name, value)| s.judge_value("a", name, value, true))
        };
        let legacy = json!({ "n": -5, "d": "soon", "xs": [1, null] });
        let e = s.validate_entity("a", None, &props(legacy.clone()), false, false).unwrap_err();
        assert_eq!(e.check(), Some("bad_value"), "{e}");
        replayed(legacy).unwrap();
        // Checks older than the typed ontology still bind a replay, with their text.
        for (bad, text) in [
            (json!({ "n": "many" }), r#"invalid: a.n must be int of at least 0, got "many""#),
            (json!({ "xs": "x" }), r#"invalid: a.xs must be list of string, got "x""#),
            (json!({ "e": "y" }), r#"invalid: a.e must be one of x, got "y""#),
        ] {
            let e = replayed(bad).unwrap_err();
            assert_eq!((e.to_string().as_str(), e.check()), (text, None));
        }
        // The kind, the state and a created object's required properties
        // are checked as for any write.
        let e = s.check_kind_and_state("a", Some("off"), false).unwrap_err();
        assert!(e.to_string().contains("state 'off' is not valid"), "{e}");
        let e = s.check_required("a", &props(json!({ "d": "soon" }))).unwrap_err();
        assert_eq!(e.to_string(), "invalid: a.n is required");
    }

    #[test]
    fn replays_keep_the_string_checks_of_a_date_property() {
        let day = prop("type = 'date'\npattern = '^20'\nmax_length = 10");
        // The calendar-day rule is skipped: it is the typed ontology's own.
        assert!(day.accepts_untyped(&json!("2026-02-30")) && day.accepts_untyped(&json!(1_792_238_400_000_i64)));
        assert!(!day.accepts(&json!("2026-02-30")) && day.refused_by_typed_rule(&json!("2026-02-30")));
        // pattern and max_length predate it: a replay still answers to them.
        for older in [json!("1999-01-01"), json!("2026-01-01T00:00")] {
            assert!(!day.accepts_untyped(&older) && !day.refused_by_typed_rule(&older), "{older}");
        }
        // Without typed fields the two judgements agree.
        let plain = prop("type = 'string'\npattern = '^a'");
        for v in [json!("ab"), json!("b"), json!(1), Value::Null] {
            assert_eq!(plain.accepts(&v), plain.accepts_untyped(&v), "{v}");
        }
    }

    fn compile_err(toml_text: &str) -> String {
        Schema::from_toml(toml_text).unwrap_err().to_string()
    }

    #[test]
    fn typed_property_declarations_compile_only_when_consistent() {
        let ok = "[object_types.a]\nproperties.n = { type = 'int', min = 0, max = 10 }\n\
                  properties.xs = { type = 'list', items = 'float', min = 0 }\n\
                  properties.d = { type = 'date' }\n\
                  [interfaces.i]\nproperties.m = { type = 'float', max = 1 }\n";
        Schema::from_toml(ok).unwrap();
        for (def, needle) in [
            ("{ type = 'string', min = 1 }", "not on string"),
            ("{ type = 'list', min = 1 }", "not on list"),
            ("{ type = 'list', items = 'string', max = 1 }", "not on list of string"),
            ("{ type = 'int', min = 5, max = 1 }", "min 5 is above max 1"),
            ("{ type = 'float', max = inf }", "max must be a finite number"),
            ("{ type = 'float', min = nan }", "min must be a finite number"),
            ("{ type = 'string', items = 'string' }", "items is allowed on a list only"),
            ("{ type = 'list', items = 'list' }", "items may not be list"),
            ("{ type = 'list', items = 'json' }", "items may not be json"),
            ("{ type = 'list', items = 'enum' }", "needs values"),
        ] {
            let e = compile_err(&format!("[object_types.a]\nproperties.p = {def}\n"));
            assert!(e.contains("a.p:") && e.contains(needle), "{def}: {e}");
        }
        let e = compile_err("[interfaces.i]\nproperties.p = { type = 'bool', max = 1 }\n");
        assert!(e.contains("interface i.p:"), "{e}");
        // Constructs that compiled before keep compiling (D7): an empty plain
        // enum is a lint finding, and interface patterns are not compiled.
        Schema::from_toml("[object_types.a]\nproperties.level = { type = 'enum', values = [] }\n").unwrap();
        Schema::from_toml("[interfaces.i]\nproperties.p = { type = 'string', pattern = '(' }\n").unwrap();
    }

    #[test]
    fn unique_tuples_name_comparable_properties() {
        let base = "[interfaces.coded]\nproperties.code = { type = 'string' }\n\
                    [object_types.party]\nproperties.email = { type = 'string' }\nproperties.score = { type = 'float' }\n\
                    [object_types.person]\nextends = 'party'\nimplements = ['coded']\nproperties.born = { type = 'date' }\n";
        assert!(Schema::from_toml(&format!("{base}[object_types.person.unique]\n")).is_err(), "a list of tuples");
        let s = Schema::from_toml(&format!("{base}[object_types.extra]\nunique = []\n")).unwrap();
        assert!(s.object_types["extra"].unique.is_empty());
        let with = |unique: &str| {
            Schema::from_toml(
                &base.replace("[object_types.person]\n", &format!("[object_types.person]\nunique = {unique}\n")),
            )
        };
        // Own, inherited and interface properties may be members.
        with("[['email'], ['born', 'code']]").unwrap();
        for (unique, needle) in [
            ("[[]]", "needs at least one property"),
            ("[['email', 'email']]", "email is listed twice"),
            ("[['nope']]", "nope is not a property of person"),
            ("[['score']]", "person.score is float"),
        ] {
            let e = with(unique).unwrap_err().to_string();
            assert!(e.contains("type person") && e.contains(needle), "{unique}: {e}");
        }
        // Members are checked in every subtype the tuple covers.
        let e = compile_err(&format!(
            "{}\n[object_types.vip]\nextends = 'person'\nproperties.email = {{ type = 'json' }}\n",
            base.replace("[object_types.person]\n", "[object_types.person]\nunique = [['email']]\n")
        ));
        assert!(e.contains("vip.email is json"), "{e}");
        // A synced type, or a synced subtype, may not declare unique.
        let synced = "[object_types.order]\nunique = [['ref']]\nproperties.ref = { type = 'string' }\n\
                      backing = { source = 'wh', table = 's.o', key = ['id'], sync = true }\n";
        assert!(compile_err(synced).contains("it is synced from a table"));
        let unsynced = synced.replace("sync = true", "sync = false");
        Schema::from_toml(&unsynced).unwrap();
        let sub = "[object_types.order]\nunique = [['ref']]\nproperties.ref = { type = 'string' }\n\
                   [object_types.web_order]\nextends = 'order'\n\
                   backing = { source = 'wh', table = 's.w', key = ['id'], sync = true }\n";
        assert!(compile_err(sub).contains("its subtype web_order is synced"), "{}", compile_err(sub));
    }

    #[test]
    fn link_declarations_compile_only_when_consistent() {
        let types = "[object_types.a]\n[object_types.b]\n";
        let link =
            |body: &str| Schema::from_toml(&format!("{types}[link_types.r]\nfrom = ['a']\nto = ['b']\n{body}\n"));
        link("card = '1..3'\ninverse_card = '0..1'\nproperties.since = { type = 'date', required = true }\nclosed = true")
            .unwrap();
        link("cardinality = 'one'\ncard = '1'").unwrap();
        link("cardinality = 'one'\ncard = '1..'").unwrap();
        for (body, needle) in [
            ("card = '0'", "the maximum must be at least 1"),
            ("card = '3..2'", "the minimum is above the maximum"),
            ("inverse_card = '2..1'", "inverse_card 2..1: the minimum is above the maximum"),
            ("cardinality = 'one'\ncard = '0..2'", "with cardinality = \"one\" the maximum must be absent or 1"),
            ("symmetric = true\ninverse_card = '0..1'", "symmetric link type takes card only"),
            ("properties.p = { type = 'string', pattern = '(' }", "properties.p: invalid pattern"),
            ("properties.p = { type = 'string', min = 0 }", "properties.p: min and max are allowed"),
        ] {
            let e = link(body).unwrap_err().to_string();
            assert!(e.contains("link type r:") && e.contains(needle), "{body}: {e}");
        }
        // A minimum needs the end it counts from.
        let e = Schema::from_toml(&format!("{types}[link_types.r]\nto = ['b']\ncard = '1..'\n")).unwrap_err();
        assert!(e.to_string().contains("needs a non-empty from"), "{e}");
        let e = Schema::from_toml(&format!("{types}[link_types.r]\nfrom = ['a']\ninverse_card = '1'\n")).unwrap_err();
        assert!(e.to_string().contains("needs a non-empty to"), "{e}");
        Schema::from_toml(&format!("{types}[link_types.r]\ncard = '0..2'\n")).unwrap();
        // A symmetric card counts both ends, but its minimum still needs a
        // non-empty from (section 4.5): a to list alone does not carry it.
        let symmetric =
            |ends: &str| Schema::from_toml(&format!("{types}[link_types.r]\nsymmetric = true\n{ends}card = '1..'\n"));
        let e = symmetric("to = ['b']\n").unwrap_err();
        assert!(e.to_string().contains("card 1..: a minimum above 0 needs a non-empty from"), "{e}");
        symmetric("from = ['a']\n").unwrap();
        symmetric("from = ['a']\nto = ['b']\n").unwrap();
        // No minimum on links a backing writes: a join table, or a foreign key.
        let e =
            link("card = '1..'\nbacking = { source = 'wh', table = 's.ab', from = 'a_id', to = 'b_id' }").unwrap_err();
        assert!(e.to_string().contains("a backing writes"), "{e}");
        let fk = "[object_types.a]\nbacking = { source = 'wh', table = 's.a', key = ['id'], links = { r = 'b_id' } }\n\
                  [object_types.b]\n[link_types.r]\nfrom = ['a']\nto = ['b']\n";
        let e = Schema::from_toml(&format!("{fk}inverse_card = '1..'\n")).unwrap_err();
        assert!(e.to_string().contains("a backing writes"), "{e}");
        // Nor a maximum (TYPED.md section 4.5, amended): one extra source row
        // would fail its whole sync chunk.
        let e = Schema::from_toml(&format!("{fk}inverse_card = '0..1'\n")).unwrap_err();
        assert!(e.to_string().contains("declares neither card nor inverse_card"), "{e}");
        Schema::from_toml(fk).unwrap();
    }

    #[test]
    fn link_types_a_backing_writes_declare_no_bound_at_all() {
        let types = "[object_types.a]\n[object_types.b]\n";
        let joined = |body: &str| {
            Schema::from_toml(&format!(
                "{types}[link_types.r]\nfrom = ['a']\nto = ['b']\n\
                 backing = {{ source = 'wh', table = 's.ab', from = 'a_id', to = 'b_id' }}\n{body}\n"
            ))
        };
        joined("").unwrap();
        for body in ["card = '0..1'", "card = '1..'", "inverse_card = '0..3'", "inverse_card = '2'"] {
            let e = joined(body).unwrap_err().to_string();
            assert!(
                e.contains("link type r:") && e.contains("a link type that a backing writes declares neither card"),
                "{body}: {e}"
            );
        }
        // A link type a foreign key of a backing names, synced or not.
        for sync in ["false", "true"] {
            let fk = format!(
                "[object_types.a]\nbacking = {{ source = 'wh', table = 's.a', key = ['id'], sync = {sync}, \
                 links = {{ r = 'b_id' }} }}\n[object_types.b]\n[link_types.r]\nfrom = ['a']\nto = ['b']\n"
            );
            let e = Schema::from_toml(&format!("{fk}card = '0..1'\n")).unwrap_err().to_string();
            assert!(e.contains("declares neither card nor inverse_card"), "sync = {sync}: {e}");
        }
    }

    #[test]
    fn a_minimum_never_holds_objects_that_sync_creates() {
        let link = |types: &str, body: &str| {
            Schema::from_toml(&format!("{types}[link_types.r]\nfrom = ['a']\nto = ['b']\n{body}\n"))
        };
        let synced =
            |kind: &str| format!("backing = {{ source = 'wh', table = 's.{kind}', key = ['id'], sync = true }}\n");
        // A synced source kind: no card minimum; a maximum, and a minimum on
        // the other end, still compile.
        let a_synced = format!("[object_types.a]\n{}[object_types.b]\n", synced("a"));
        let e = link(&a_synced, "card = '1..'").unwrap_err().to_string();
        assert!(
            e.contains("link type r: card 1..: a minimum above 0 is not allowed because a, a from kind, is synced"),
            "{e}"
        );
        link(&a_synced, "card = '0..2'\ninverse_card = '1..'").unwrap();
        // A synced subtype of a target kind: no inverse_card minimum.
        let sub_synced =
            format!("[object_types.a]\n[object_types.b]\n[object_types.web_b]\nextends = 'b'\n{}", synced("w"));
        let e = link(&sub_synced, "inverse_card = '1'").unwrap_err().to_string();
        assert!(e.contains("inverse_card 1: a minimum above 0 is not allowed because web_b, a to kind"), "{e}");
        link(&sub_synced, "card = '1'\ninverse_card = '0..1'").unwrap();
        // An interface end reaches the synced kinds that implement it.
        let by_iface = format!(
            "[interfaces.i]\n[object_types.a]\nimplements = ['i']\n{}[object_types.b]\n\
             [link_types.r]\nfrom = ['i']\nto = ['b']\ncard = '1..'\n",
            synced("a")
        );
        assert!(Schema::from_toml(&by_iface).unwrap_err().to_string().contains("because a, a from kind"));
        // A symmetric card counts both ends, so either list's synced kind refuses a minimum.
        let e = link(&format!("[object_types.a]\n[object_types.b]\n{}", synced("b")), "symmetric = true\ncard = '1..'")
            .unwrap_err()
            .to_string();
        assert!(e.contains("because b, an end kind, is synced"), "{e}");
        // A sync = false backing writes no objects on its own.
        link(&a_synced.replace("sync = true", "sync = false"), "card = '1..'").unwrap();
    }

    #[test]
    fn cardinality_one_caps_the_minimum_at_one() {
        let link = |body: &str| {
            Schema::from_toml(&format!(
                "[object_types.a]\n[object_types.b]\n[link_types.r]\nfrom = ['a']\nto = ['b']\n\
                 cardinality = 'one'\n{body}\n"
            ))
        };
        for fits in ["card = '0..1'", "card = '1'", "card = '1..'", "card = '0..'"] {
            link(fits).unwrap();
        }
        for body in ["card = '2..'", "card = '3..'"] {
            let e = link(body).unwrap_err().to_string();
            assert!(e.contains("with cardinality = \"one\" the minimum must be at most 1"), "{body}: {e}");
        }
        // The maximum's own rule still speaks first for a range above 1.
        assert!(link("card = '2..3'").unwrap_err().to_string().contains("the maximum must be absent or 1"));
    }

    #[test]
    fn instructions_are_bounded() {
        let long = "x".repeat(MAX_INSTRUCTION_CHARS + 1);
        let e = compile_err(&format!("[object_types.a]\ninstruction = '{long}'\n"));
        assert!(e.contains("type a: instruction has 1001 characters"), "{e}");
        let e = compile_err(&format!("[object_types.a]\n[link_types.r]\ninstruction = '{long}'\n"));
        assert!(e.contains("link type r: instruction has 1001"), "{e}");
        let fits = "é".repeat(MAX_INSTRUCTION_CHARS);
        Schema::from_toml(&format!("[object_types.a]\ninstruction = '{fits}'\n")).unwrap();
    }

    #[test]
    fn layers_merge_the_typed_object_fields() {
        let mut s = Schema::from_toml(
            "[object_types.a]\nproperties.x = { type = 'string' }\nproperties.y = { type = 'string' }\n\
             unique = [['x']]\nclosed = true\ninstruction = 'Create one per x.'\n",
        )
        .unwrap();
        s.extend_toml("[object_types.a]\ndescription = 'A'\n").unwrap();
        let a = &s.object_types["a"];
        assert_eq!(
            (a.unique.clone(), a.closed, a.instruction.as_str()),
            (vec![vec!["x".to_string()]], true, "Create one per x.")
        );
        s.extend_toml("[object_types.a]\nunique = [['y']]\ninstruction = 'Per y.'\nclosed = false\n").unwrap();
        let tuples = |names: &[&[&str]]| -> Vec<Vec<String>> {
            names.iter().map(|t| t.iter().map(|m| m.to_string()).collect()).collect()
        };
        let a = &s.object_types["a"];
        assert_eq!(
            (a.unique.clone(), a.closed, a.instruction.as_str()),
            (tuples(&[&["x"], &["y"]]), true, "Per y."),
            "a layer adds unique tuples and never drops the earlier ones"
        );
        // A layer that restates a tuple does not repeat it.
        s.extend_toml("[object_types.a]\nunique = [['y'], ['x', 'y']]\n").unwrap();
        assert_eq!(s.object_types["a"].unique, tuples(&[&["x"], &["y"], &["x", "y"]]));
    }

    #[test]
    fn typed_features_are_noticed_wherever_they_are_declared() {
        assert!(!Schema::enterprise().uses_typed_features());
        assert_eq!(Schema::enterprise().min_writer(), None);
        let base = "[object_types.a]\nproperties.s = { type = 'string' }\n[object_types.b]\n[link_types.r]\nfrom = ['a']\nto = ['b']\n";
        for extra in [
            "[object_types.c]\nproperties.d = { type = 'date' }\n",
            "[object_types.c]\nproperties.n = { type = 'int', min = 0 }\n",
            "[object_types.c]\nproperties.n = { type = 'float', max = 1 }\n",
            "[object_types.c]\nproperties.l = { type = 'list', items = 'string' }\n",
            "[interfaces.i]\nproperties.d = { type = 'date' }\n",
            "[object_types.c]\nproperties.s = { type = 'string' }\nunique = [['s']]\n",
            "[object_types.c]\nclosed = true\n",
            "[object_types.c]\ninstruction = 'x'\n",
            "[link_types.q]\nproperties.since = { type = 'string' }\n",
            "[link_types.q]\nclosed = true\n",
            "[link_types.q]\ncard = '0..1'\n",
            "[link_types.q]\ninverse_card = '0..1'\n",
            "[link_types.q]\ninstruction = 'x'\n",
            "[shapes.sh]\ntarget = 'a'\nproperties = [{ path = 'prop.s', datatype = 'date' }]\n",
        ] {
            let s = Schema::from_toml(&format!("{base}{extra}")).unwrap();
            assert!(s.uses_typed_features(), "{extra}");
            assert_eq!(s.min_writer(), Some(TYPED_WRITER), "{extra}");
        }
        assert!(!Schema::from_toml(base).unwrap().uses_typed_features());
    }

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn changed_values_are_judged_by_closed_kinds_and_kept_requirements() {
        let s = Schema::from_toml(
            "[interfaces.i]\nproperties.label = { type = 'string' }\n\
             [object_types.a]\nclosed = true\nimplements = ['i']\n\
             properties.n = { type = 'int', min = 1, required = true }\n\
             [object_types.b]\nextends = 'a'\n[object_types.open]\n",
        )
        .unwrap();
        assert!(s.is_closed("a") && s.is_closed("b") && !s.is_closed("open") && !s.is_closed("missing"));
        // Declared by an interface, or engine-defined: accepted on a closed kind.
        for (name, value) in [("label", json!("x")), ("visibility", json!("restricted")), ("acl", json!(["ada"]))] {
            s.judge_value("b", name, &value, false).unwrap();
        }
        let e = s.judge_value("b", "colour", &json!("red"), false).unwrap_err();
        assert_eq!(e.to_string(), "invalid: b.colour is not declared, and b is closed [check: undeclared_property]");
        s.judge_value("open", "colour", &json!("red"), false).unwrap();
        assert_eq!(s.judge_value("a", "n", &json!(0), false).unwrap_err().check(), Some("bad_value"));
        // A replay is judged by the older rules alone (D6).
        s.judge_value("b", "colour", &json!("red"), true).unwrap();
        s.judge_value("a", "n", &json!(0), true).unwrap();
        assert!(s.judge_value("a", "n", &json!("x"), true).is_err());
        // Required on update: held before and gone after is refused; an
        // object that already lacked it is left alone (D3).
        let e = s.check_required_kept("a", &map(json!({ "n": 2 })), &Map::new()).unwrap_err();
        assert_eq!(e.check(), Some("required_removed"));
        s.check_required_kept("a", &Map::new(), &Map::new()).unwrap();
        // Connector rows are pre-validated with the closed check too.
        let row = map(json!({ "n": 1, "colour": "red" }));
        assert_eq!(s.validate_entity("a", None, &row, true, false).unwrap_err().check(), Some("undeclared_property"));
        for (name, value) in &row {
            s.judge_value("a", name, value, true).unwrap();
        }
    }

    #[test]
    fn link_property_maps_are_judged_whole() {
        let s = Schema::from_toml(
            "[object_types.a]\n[link_types.r]\nfrom = ['a']\nto = ['a']\nclosed = true\n\
             properties.since = { type = 'date' }\n\
             properties.role = { type = 'enum', values = ['lead'], required = true }\n\
             [link_types.open]\nfrom = ['a']\nto = ['a']\n",
        )
        .unwrap();
        let r = s.link_type("r").unwrap();
        r.check_props(&map(json!({ "role": "lead", "since": "2026-01-31" }))).unwrap();
        r.check_props(&map(json!({ "role": "lead", "since": null }))).unwrap();
        for (props, check) in [
            (json!({ "role": "boss" }), "bad_value"),
            (json!({ "role": "lead", "since": "2026-02-30" }), "bad_value"),
            (json!({ "since": "2026-01-31" }), "required_missing"),
            (json!({ "role": null }), "required_missing"),
            (json!({ "role": "lead", "weight": 1 }), "undeclared_property"),
        ] {
            assert_eq!(r.check_props(&map(props.clone())).unwrap_err().check(), Some(check), "{props}");
        }
        // Without properties and not closed: any map, as before.
        s.link_type("open").unwrap().check_props(&map(json!({ "anything": [1, 2] }))).unwrap();
    }
}
