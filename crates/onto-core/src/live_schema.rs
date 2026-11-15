//! Live schema: object types, properties, link types, interfaces, action
//! types, rules, shapes, automations, metrics and glossary terms changed as
//! data at runtime.
//!
//! A [`SchemaChangeSet`] is validated (the resulting schema must compile),
//! previewed with an impact report over the live graph ([`SchemaPlan`]:
//! entities and links in scope, breaking or not), migrated explicitly when it
//! breaks data in use ([`Migration`]), and committed atomically with its
//! migration as a new [`SchemaVersion`] plus a `schema.change` audit event.
//! Every version keeps the full schema document and its diff, so any version
//! can be read back, compared, restored or undone.
//!
//! A plan is semantic as well as structural. Besides the entities and links
//! in scope (the blast radius) it reports:
//!
//! * **Consequences** ([`Consequences`]): the facts the reasoner derives
//!   under the planned schema and not under the current one, and the reverse,
//!   over the same graph. An inference is not an assertion, so a change that
//!   touches no entity and no link can still change what the ontology
//!   entails: marking `depends_on` transitive adds a derived fact for every
//!   dependency chain. The change is *conservative* when no added fact is
//!   stated purely in the current vocabulary; derived facts are the engine's
//!   opinion (`derived`), not a checker's verdict.
//! * **Risk** ([`Risk`]): `high` when the change is breaking, needs a
//!   migration or violates a lock; `medium` when it deletes or renames a
//!   definition, removes a derived fact, or is not shown to be conservative;
//!   `low` when it is purely additive and conservative. Every level carries
//!   its reasons.
//! * **Lock violations** (see [`crate::locks`]): a plan that deletes, renames
//!   or breaks a locked definition is not applicable unless an admin passes
//!   `override_locks`.
//! * **Likely renames** ([`LikelyRename`]): a change set that deletes one
//!   definition and adds a similar one in the same section probably meant a
//!   rename, which keeps the data a delete would orphan.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use crate::action_types::Risk;
use crate::action_types::{ActionType, Check};
use crate::automate::{Automation, Enablements};
use crate::engine::{ActionContext, Extra, LinkEnd, link_bounds, unique_text};
use crate::graph::{Graph, LinkKey};
use crate::locks::{self, LockViolation, SchemaLock};
use crate::metrics::MetricDef;
use crate::model::{Entity, EntityInput, EntityRef, Id, LinkInput, Mutation};
use crate::policy::{self, Access, Principal, Role};
use crate::proposals::Proposer;
use crate::reason::{self, AddedFact, Closure, Fact, ReasonOptions};
use crate::schema::{
    Analysis, Card, Cardinality, InterfaceType, LinkType, ObjectType, PropType, PropertyDef, ROW_ACCESS_PROPS, Rule,
    Schema, TYPED_WRITER,
};
use crate::shape_model::{Shape, ShapePath};
use crate::store::Store;
use crate::time::{fmt_ts, now_ms};
use crate::{Error, Ontology, Result};

/// KV namespace holding the head pointer (`head`) and the config baseline (`config`).
pub const NS_SCHEMA: &str = "schema";
/// KV namespace holding one [`SchemaVersion`] per key (`{version:012}`).
pub const NS_VERSIONS: &str = "schema.version";

/// Who may change the schema, file proposals and approve them.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Governance {
    /// Accept schema changes through the API at all.
    pub live_edits: bool,
    /// Roles that may apply a change set directly, without a proposal.
    pub apply_roles: Vec<Role>,
    /// Roles that may approve or reject proposals.
    pub approve_roles: Vec<Role>,
    /// Roles that may file proposals (empty: anyone who can read).
    pub propose_roles: Vec<Role>,
    /// Approvals a proposal needs before it is applied.
    pub required_approvals: usize,
    /// May the proposer approve their own proposal?
    pub allow_self_approval: bool,
    /// May agents write the graph directly (`entity.upsert`, `link.create`,
    /// `graph.apply`, `ingest.batch`, …)? Off: they change it through action
    /// types, whose checks, risk and audit apply.
    pub agent_raw_writes: bool,
}

impl Default for Governance {
    fn default() -> Self {
        Self {
            live_edits: true,
            apply_roles: vec![Role::Admin],
            approve_roles: vec![Role::Admin],
            propose_roles: Vec::new(),
            required_approvals: 1,
            allow_self_approval: false,
            agent_raw_writes: false,
        }
    }
}

impl Governance {
    /// Agents never apply schema changes directly, whatever roles they hold.
    pub fn can_apply(&self, p: &Principal) -> bool {
        p.has(Role::System) || (!p.is_agent() && p.has_any(&self.apply_roles))
    }

    /// Agents never approve, whatever roles they hold.
    pub fn can_approve(&self, p: &Principal) -> bool {
        p.has(Role::System) || (!p.is_agent() && p.has_any(&self.approve_roles))
    }

    pub fn can_propose(&self, p: &Principal) -> bool {
        p.allows(Access::Read) && (self.propose_roles.is_empty() || p.is_privileged() || p.has_any(&self.propose_roles))
    }
}

/// Where the active schema comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaMode {
    /// Stored versions are authoritative; edits to the schema files since the
    /// last import are applied on open as a new version.
    #[default]
    Live,
    /// The schema files are authoritative; API changes are refused.
    Config,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlossarySection {
    Kinds,
    Relations,
    Dimensions,
}

/// One edit to the schema. `put_*` creates or replaces; `delete_*` removes;
/// `rename_*` moves a definition, rewrites references to it and migrates the
/// data that uses it.
// Object type definitions dwarf the other variants; change sets are short
// lists, so boxing them would only cost every caller a `Box::new`.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SchemaChange {
    PutObjectType {
        name: String,
        def: ObjectType,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        migrations: Vec<Migration>,
    },
    DeleteObjectType {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        migrations: Vec<Migration>,
    },
    /// Entity ids change from `from:key` to `to:key`; old ids redirect.
    RenameObjectType {
        from: String,
        to: String,
    },
    PutProperty {
        object_type: String,
        name: String,
        def: PropertyDef,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        migrations: Vec<Migration>,
    },
    DeleteProperty {
        object_type: String,
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        migrations: Vec<Migration>,
    },
    RenameProperty {
        object_type: String,
        from: String,
        to: String,
    },
    PutLinkType {
        name: String,
        def: LinkType,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        migrations: Vec<Migration>,
    },
    DeleteLinkType {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        migrations: Vec<Migration>,
    },
    RenameLinkType {
        from: String,
        to: String,
    },
    PutInterface {
        name: String,
        def: InterfaceType,
    },
    DeleteInterface {
        name: String,
    },
    PutActionType {
        name: String,
        def: ActionType,
    },
    DeleteActionType {
        name: String,
    },
    PutRule {
        def: Rule,
    },
    DeleteRule {
        name: String,
    },
    PutShape {
        name: String,
        def: Shape,
    },
    DeleteShape {
        name: String,
    },
    /// Define or replace an automation. Enablement is state: a changed
    /// definition is inactive until a person enables it again.
    PutAutomation {
        name: String,
        def: Automation,
    },
    DeleteAutomation {
        name: String,
    },
    PutMetric {
        name: String,
        def: MetricDef,
    },
    DeleteMetric {
        name: String,
    },
    PutGlossaryTerm {
        section: GlossarySection,
        word: String,
        target: String,
    },
    DeleteGlossaryTerm {
        section: GlossarySection,
        word: String,
    },
    SetAnalysis {
        def: Analysis,
    },
}

/// What to do with existing data that a change would otherwise break.
/// Attached to a change, unset selectors (`kind`, `property`, `rel`) default
/// to the change's own target.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Migration {
    /// Delete entities of a kind that is removed.
    DeleteEntities {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
    },
    /// Move entities to another kind (ids become `to:key`; old ids redirect).
    Retype {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        to: String,
    },
    /// Rewrite states the new definition no longer allows.
    MapStates {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default)]
        map: BTreeMap<String, String>,
        /// State for values not in `map`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
    },
    /// Replace values that no longer fit (and fill missing required values).
    SetDefault {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        property: Option<String>,
        value: Value,
    },
    /// Coerce values to the new type (`"3"` → 3, 3 → `"3"`, `"true"` → true,
    /// scalar → list); values that cannot be converted are dropped.
    Convert {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        property: Option<String>,
    },
    /// Remove values that no longer fit, or all values of a removed property.
    DropValues {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        property: Option<String>,
    },
    /// Remove links of a removed relation, or links that no longer fit.
    DeleteLinks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rel: Option<String>,
    },
    /// Re-create links of a removed relation under another relation.
    MoveLinks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rel: Option<String>,
        to: String,
    },
    /// For a relation that becomes single-valued: keep each source's newest link.
    KeepLatest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rel: Option<String>,
    },
    /// Accept a break that needs no data change (a renamed inverse, a kind or
    /// relation kept as untyped data in a non-strict ontology). With a
    /// `check` (one of [`ACKNOWLEDGE_CHECKS`]) it accepts instead the stored
    /// data that a new enforced declaration breaks, for that check only: the
    /// data stays and the declaration binds new writes (docs/design/TYPED.md
    /// section 7.1). A bare `acknowledge` accepts none of those.
    Acknowledge {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check: Option<String>,
    },
}

/// The checks an `acknowledge` may name: each accepts the issues of one
/// detector of a new enforced declaration (docs/design/TYPED.md section
/// 7.1). `unique_conflict`: objects that share a new unique tuple;
/// `undeclared_property`: values a newly closed type does not declare;
/// `link_properties`: links whose properties do not fit; `card`: objects
/// outside new link-count bounds.
pub const ACKNOWLEDGE_CHECKS: [&str; 4] = ["unique_conflict", "undeclared_property", "link_properties", "card"];

impl Migration {
    /// Does this migration use something the typed ontology added (an
    /// `acknowledge` with a `check`)? A build before it would read it as a
    /// bare `acknowledge` and drop the check from a stored change set.
    pub fn uses_typed_features(&self) -> bool {
        matches!(self, Migration::Acknowledge { check: Some(_), .. })
    }
}

/// Changes applied together as one schema version.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SchemaChangeSet {
    #[serde(default)]
    pub changes: Vec<SchemaChange>,
    /// Why (stored with the version and the audit event).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// Refuse with a conflict when the active schema version differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<u64>,
    /// Migrations for the whole set, in addition to per-change ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub migrations: Vec<Migration>,
    /// Proceed although the set deletes, renames or breaks locked
    /// definitions. Honoured for admins only; overridden violations stay in
    /// the plan and are recorded in the `schema.change` event.
    #[serde(default, skip_serializing_if = "is_false")]
    pub override_locks: bool,
}

impl SchemaChangeSet {
    /// The writer version a store holding this change set must require
    /// (`head.min_writer`, docs/design/TYPED.md D8): [`TYPED_WRITER`] when a
    /// change [uses typed features](SchemaChange::uses_typed_features), else
    /// `None`. Stored proposals and schema versions keep their change set,
    /// and an older build would drop the typed fields on its next write.
    pub fn min_writer(&self) -> Option<i32> {
        let typed = self.changes.iter().any(SchemaChange::uses_typed_features)
            || self.migrations.iter().any(Migration::uses_typed_features);
        typed.then_some(TYPED_WRITER)
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffKind {
    Added,
    Removed,
    Modified,
}

/// One differing definition between two schemas.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiffEntry {
    /// `object_types`, `link_types`, `interfaces`, `action_types`, `metrics`,
    /// `rules`, `shapes`, `glossary.kinds|relations|dimensions` or `analysis`.
    pub section: String,
    pub name: String,
    pub change: DiffKind,
    /// Changed fields of a modified entry (`states`, `properties.priority`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SchemaDiff {
    pub entries: Vec<DiffEntry>,
}

impl SchemaDiff {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `+object_types.incident ~link_types.owns -rules.escalate`.
    pub fn summary(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|e| {
                let sign = match e.change {
                    DiffKind::Added => '+',
                    DiffKind::Removed => '-',
                    DiffKind::Modified => '~',
                };
                format!("{sign}{}.{}", e.section, e.name)
            })
            .collect()
    }
}

/// What one change does to the live graph.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChangeImpact {
    pub index: usize,
    pub op: String,
    pub target: String,
    pub summary: String,
    pub breaking: bool,
    /// Why it is breaking (each resolved by a migration, or listed in
    /// `needs_migration`). A change that is not breaking lists here the
    /// enforced declarations it removes or loosens ("drops unique (email)
    /// of person"), which raise the plan's risk to at least medium
    /// (docs/design/TYPED.md section 7.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    /// Entities in scope: of the kind (and its subtypes), or holding the property.
    pub entities: usize,
    /// Links in scope: of the relation, or touching removed entities. An
    /// edit of a link type that leaves its endpoints, cardinality, symmetry,
    /// inverse, backing, link properties, `closed`, `card` and
    /// `inverse_card` alone (a flag such as `transitive`, a weight, a label,
    /// an instruction) touches none; what it does to entailment is in the
    /// plan's consequences.
    pub links: usize,
    /// The first entities and links (`from -rel-> to`) in scope that the
    /// planner may read; a stored plan holds none (each reader gets their
    /// own, see [`SchemaPlan::without_reader_facts`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<Id>,
}

/// The first stored objects or links one issue of a new enforced
/// declaration names (docs/design/TYPED.md section 7.1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueSample {
    /// The check an `acknowledge` names to accept the issue (one of
    /// [`ACKNOWLEDGE_CHECKS`]).
    pub check: String,
    /// The change the issue is attributed to (absent: the whole set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<usize>,
    /// The issue's reason, with its count, as the change lists it.
    pub reason: String,
    /// Object ids, or links as `from -rel-> to`: at most
    /// [`ISSUE_SAMPLES`], and only objects the planner may read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<String>,
}

/// Objects or links one [`IssueSample`] names at most.
pub const ISSUE_SAMPLES: usize = 10;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationSummary {
    pub entities_updated: usize,
    pub entities_deleted: usize,
    pub entities_retyped: usize,
    pub links_deleted: usize,
    pub links_moved: usize,
    pub mutations: usize,
}

impl MigrationSummary {
    pub fn is_empty(&self) -> bool {
        self.mutations == 0
    }
}

/// Dry-run result of a change set against the current schema and graph.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SchemaPlan {
    pub base_version: u64,
    /// The result compiles and the migration stages cleanly.
    pub valid: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Some change invalidates existing data or vocabulary in use.
    pub breaking: bool,
    /// Breaking effects no migration resolves; applying is refused until
    /// each one gets a migration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_migration: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub changes: Vec<ChangeImpact>,
    pub diff: SchemaDiff,
    /// Distinct entities in scope of any change.
    pub entities_affected: usize,
    /// Distinct links in scope of any change.
    pub links_affected: usize,
    pub migration: MigrationSummary,
    /// The facts that appear and disappear from the closure (see
    /// [`Consequences`]). Present on every plan the engine computes (a
    /// skipped block says why when they could not be computed); absent from
    /// plans stored before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consequences: Option<Consequences>,
    /// `low`, `medium` or `high`, explained by `risk_reasons`.
    #[serde(default)]
    pub risk: Risk,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_reasons: Vec<String>,
    /// Locked definitions the change deletes, renames or breaks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locked_violations: Vec<LockViolation>,
    /// Deletes paired with similar new definitions: probably renames.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub likely_renames: Vec<LikelyRename>,
    /// Shape results that appear and disappear under the planned schema
    /// (see [`PlanShapes`]); absent from plans stored before the field
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shapes: Option<PlanShapes>,
    /// Findings of lint checks that compare the change with stored state:
    /// `automation_closure_changed` for each enabled automation the change
    /// would stop (it stays inactive until a person enables it again).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lint: Vec<crate::lint::Finding>,
    /// Samples of the stored data that new enforced declarations break, one
    /// entry per issue (see [`IssueSample`]). They name objects, so they are
    /// computed per reader: a stored plan (a proposal) holds none, and its
    /// changes' reasons and `needs_migration` keep the counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issue_samples: Vec<IssueSample>,
    /// Texts among the changes' reasons, `needs_migration` and the warnings
    /// that name what only this plan's planner may read (the undeclared
    /// properties a closed type finds are data, not vocabulary), each with
    /// the text a stored plan keeps instead. Never serialized: see
    /// [`Self::without_reader_facts`].
    #[serde(skip)]
    pub(crate) private_texts: Vec<(String, String)>,
}

/// What a plan's shape delta means.
pub const PLAN_SHAPES_MEANS: &str = "Shape results under the planned schema that the current schema does not \
     produce (new_results) and the reverse (resolved), over the graph as it stands now and as the planner may see \
     it, asserted facts only (inferred = false); migrations are not applied. A shape report is a measurement, not a \
     proof; with complete false some results were cut and the counts are lower bounds.";

/// Results a plan's shape delta lists per side.
const PLAN_SHAPE_SAMPLES: usize = 20;

/// Results one side of a plan's shape delta may hold before it is cut.
const PLAN_SHAPE_LIMIT: usize = 100_000;

/// The shape results a schema change makes appear and disappear.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanShapes {
    /// The verdict under the current schema (absent when skipped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<crate::shapes::ShapeVerdict>,
    /// The verdict under the planned schema (absent when skipped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<crate::shapes::ShapeVerdict>,
    /// Results the planned schema produces that the current one does not.
    pub new_results: usize,
    /// Results of the current schema the planned one no longer produces.
    pub resolved: usize,
    pub samples: PlanShapeSamples,
    /// False when either report was cut (the counts are then lower bounds).
    pub complete: bool,
    /// Why the delta was not computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    pub means: String,
}

/// The first results on each side of a plan's shape delta.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanShapeSamples {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_results: Vec<crate::shapes::ShapeResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<crate::shapes::ShapeResult>,
}

impl PlanShapes {
    /// A block that says why it holds nothing.
    pub fn skipped(reason: impl Into<String>) -> Self {
        Self { skipped: Some(reason.into()), means: PLAN_SHAPES_MEANS.into(), ..Default::default() }
    }
}

/// The shape delta of replacing `base` with `new` over `g` as `can_read`
/// sees it (skipped above the size cap of [`schema_consequences`]).
pub fn plan_shapes(base: &Schema, new: &Schema, g: &Graph, can_read: &dyn Fn(&Entity) -> bool) -> PlanShapes {
    if base.shapes.is_empty() && new.shapes.is_empty() {
        return PlanShapes::skipped("neither schema defines shapes");
    }
    let floor = asserted_floor(g, can_read);
    if floor > MAX_CONSEQUENCE_FACTS {
        return PlanShapes::skipped(too_large(floor));
    }
    let q = crate::shapes::ShapesQuery { limit: PLAN_SHAPE_LIMIT, ..Default::default() };
    let before = crate::shapes::validate(base, g, None, &q, can_read);
    let after = crate::shapes::validate(new, g, None, &q, can_read);
    let d = crate::shapes::delta(&before, &after);
    PlanShapes {
        before: Some(d.before),
        after: Some(d.after),
        new_results: d.new_results.len(),
        resolved: d.resolved.len(),
        samples: PlanShapeSamples {
            new_results: d.new_results.into_iter().take(PLAN_SHAPE_SAMPLES).collect(),
            resolved: d.resolved.into_iter().take(PLAN_SHAPE_SAMPLES).collect(),
        },
        complete: d.complete,
        skipped: None,
        means: PLAN_SHAPES_MEANS.into(),
    }
}

impl SchemaPlan {
    /// Can this plan be applied as is?
    pub fn applicable(&self) -> bool {
        self.valid && self.needs_migration.is_empty() && self.locked_violations.iter().all(|v| v.overridden)
    }

    /// Strip what belongs to one reader before the plan is stored where
    /// others read it (a proposal): the consequences are facts as the
    /// planner may see them, so the stored block holds none (only a note
    /// that they are computed per reader), and the risk is reassessed
    /// without them. The issue samples and the changes' samples go, and the
    /// texts that name what only the planner may read
    /// ([`Self::private_texts`]) are replaced by ones that name nothing ("1
    /// vendor entities hold properties that closed vendor does not
    /// declare"), in the changes' reasons, `needs_migration`, the warnings,
    /// the lock violations and the risk reasons (D10).
    pub(crate) fn without_reader_facts(&mut self, set: &SchemaChangeSet) {
        // Samples name the objects the planner may read, and some texts the
        // properties they hold: a stored plan keeps neither (its readers get
        // their own samples, with the texts they may read).
        self.issue_samples.clear();
        for imp in &mut self.changes {
            imp.sample.clear();
        }
        self.neutralize();
        if self.consequences.is_none() {
            return;
        }
        self.consequences = Some(Consequences::skipped(STORED_CONSEQUENCES, SCHEMA_CONSEQUENCES_MEANS));
        // Shape results name the focus entities the planner may see.
        if self.shapes.is_some() {
            self.shapes = Some(PlanShapes::skipped(STORED_SHAPES));
        }
        (self.risk, self.risk_reasons) = assess_risk(self, set);
    }

    /// Replace the texts that name what only this plan's planner may read
    /// with the ones a stored plan keeps: the errors that quote stored data
    /// ([`stored_error`]), and [`Self::private_texts`]. The issues of one
    /// kind share one neutral text, which a list then holds once. A lock
    /// violation and the risk quote a change's reasons whole, so they quote
    /// its neutral reasons.
    fn neutralize(&mut self) {
        for e in &mut self.errors {
            *e = stored_error(e);
        }
        let private = std::mem::take(&mut self.private_texts);
        if private.is_empty() {
            return;
        }
        let neutral = |texts: &mut Vec<String>| {
            let mut swapped: HashSet<usize> = HashSet::new();
            for (i, t) in texts.iter_mut().enumerate() {
                if let Some((_, n)) = private.iter().find(|(p, _)| p == t) {
                    t.clone_from(n);
                    swapped.insert(i);
                }
            }
            // A neutral text that another entry says already goes.
            let plain: HashSet<String> =
                texts.iter().enumerate().filter(|(i, _)| !swapped.contains(i)).map(|(_, t)| t.clone()).collect();
            let mut seen: HashSet<String> = HashSet::new();
            let mut i = 0;
            texts.retain(|t| {
                let keep = !swapped.contains(&i) || (!plain.contains(t) && seen.insert(t.clone()));
                i += 1;
                keep
            });
        };
        // Each change's reasons as a lock violation and the risk quote them
        // (the whole list), before and after.
        let mut quoted: Vec<(String, String, String)> = Vec::new();
        for imp in &mut self.changes {
            let before = imp.reasons.join("; ");
            neutral(&mut imp.reasons);
            let after = imp.reasons.join("; ");
            if before != after {
                quoted.push((format!("{} {}", imp.op, imp.target), before, after));
            }
        }
        neutral(&mut self.needs_migration);
        neutral(&mut self.warnings);
        for v in &mut self.locked_violations {
            let swap = quoted.iter().filter(|(change, _, _)| *change == v.change).find_map(|(_, before, after)| {
                let rest = v.reason.strip_prefix(&locks::breaking_reason(before))?;
                // What may follow the quote: where a rename moves the lock.
                (rest.is_empty() || rest.starts_with(" (")).then(|| format!("{}{rest}", locks::breaking_reason(after)))
            });
            if let Some(reason) = swap {
                v.reason = reason;
            }
        }
        for r in &mut self.risk_reasons {
            let swap = quoted.iter().find_map(|(change, before, after)| {
                if *r == breaking_risk(change, before) {
                    Some(breaking_risk(change, after))
                } else {
                    (*r == loosening_risk(change, before)).then(|| loosening_risk(change, after))
                }
            });
            if let Some(reason) = swap {
                *r = reason;
            }
        }
    }

    /// The parts of this plan a refusal and the audit event of a commit
    /// say, as a record that others read keeps them: naming nothing only
    /// this plan's planner may read (D10), as a stored plan does
    /// ([`Self::without_reader_facts`]).
    fn stored_copy(&self) -> SchemaPlan {
        let mut stored = SchemaPlan {
            valid: self.valid,
            errors: self.errors.clone(),
            needs_migration: self.needs_migration.clone(),
            changes: self.changes.clone(),
            locked_violations: self.locked_violations.clone(),
            private_texts: self.private_texts.clone(),
            ..Default::default()
        };
        stored.neutralize();
        stored
    }

    /// The refusal of a plan that cannot be applied ([`Self::refusal`]) as a
    /// record that others read keeps it (a failed proposal's error and its
    /// audit event): naming nothing only this plan's planner may read
    /// (D10), as a stored plan does ([`Self::without_reader_facts`]).
    pub(crate) fn stored_refusal(&self) -> Error {
        self.stored_copy().refusal()
    }

    /// The lock violations an admin overrides, as the `schema.change`
    /// audit event records them for every reader: their reasons name
    /// nothing only this plan's planner may read (D10). A commit that
    /// overrides no lock (most of them) copies nothing: this runs under the
    /// graph write lock.
    pub(crate) fn stored_overrides(&self) -> Vec<LockViolation> {
        if !self.locked_violations.iter().any(|v| v.overridden) {
            return Vec::new();
        }
        self.stored_copy().locked_violations.into_iter().filter(|v| v.overridden).collect()
    }

    /// Take the reader-dependent parts of `fresh` (the same change set
    /// planned now, against the same schema version, for one reader): its
    /// consequences, issue samples, the changes' samples and lock
    /// violations, and the risk they imply.
    pub(crate) fn with_reader_view(&mut self, fresh: &SchemaPlan, set: &SchemaChangeSet) {
        self.consequences = fresh.consequences.clone();
        self.issue_samples = fresh.issue_samples.clone();
        for imp in &mut self.changes {
            if let Some(f) = fresh.changes.iter().find(|f| f.index == imp.index) {
                imp.sample.clone_from(&f.sample);
            }
        }
        self.shapes = fresh.shapes.clone();
        self.lint = fresh.lint.clone();
        self.locked_violations = fresh.locked_violations.clone();
        (self.risk, self.risk_reasons) = assess_risk(self, set);
    }

    /// The refusal for a plan that cannot be applied.
    pub fn refusal(&self) -> Error {
        if !self.valid {
            Error::Invalid(format!("schema change rejected: {}", self.errors.join("; ")))
        } else if self.locked_violations.iter().any(|v| !v.overridden) {
            Error::Conflict(locks::refusal_text(&self.locked_violations))
        } else {
            Error::Conflict(format!("breaking change needs a migration: {}", self.needs_migration.join("; ")))
        }
    }
}

/// The start of the plan error of a migration that does not stage cleanly
/// ([`Ontology::check_migration`]). The refusal it quotes names stored
/// objects and values.
const MIGRATION_INVALID: &str = "migration does not validate";

/// The start of the plan error of a retype onto an id that exists. It names
/// both ids.
const RETYPE_TAKEN: &str = "cannot retype ";

/// A plan error as a record that others read keeps it (D10): an error that
/// quotes stored data (the staged migration's refusal, a retype onto an
/// existing id) says only what failed; every other error names vocabulary
/// and stays as it is.
fn stored_error(e: &str) -> String {
    if e.starts_with(MIGRATION_INVALID) {
        format!("{MIGRATION_INVALID} (its error names stored data, which this record leaves out)")
    } else if e.starts_with(RETYPE_TAKEN) {
        format!("{RETYPE_TAKEN}an object: its new id already exists")
    } else {
        e.to_string()
    }
}

/// A plan error as a planner who may not read every object it quotes sees
/// it (D10): like [`stored_error`], it says only what failed.
fn unreadable_error(e: &str) -> String {
    if e.starts_with(MIGRATION_INVALID) {
        format!("{MIGRATION_INVALID} (its error names objects you may not read)")
    } else {
        stored_error(e)
    }
}

/// Whether `p` may read every object `mutations` touch: each object they
/// write, patch or delete, and both ends of each link. An object the
/// migration creates (a retyped one) is judged by what it is written with;
/// a link end that is neither stored nor written counts as unreadable.
fn reads_every_touched(p: &Principal, g: &Graph, mutations: &[Mutation], default_ws: &str) -> bool {
    let created: HashMap<String, &EntityInput> = mutations
        .iter()
        .filter_map(|m| match m {
            Mutation::Upsert(input) => crate::engine::entity_id(input).ok().map(|(id, _)| (id, input)),
            _ => None,
        })
        .collect();
    let readable = |id: &str| match g.get(id) {
        Some(e) => policy::visible(p, e, g),
        None => created.get(id).is_some_and(|input| {
            let e = Entity {
                id: id.to_string(),
                kind: input.kind.clone(),
                workspace: input.workspace.clone().unwrap_or_else(|| default_ws.to_string()),
                title: String::new(),
                state: None,
                props: input.props.clone(),
                aliases: Vec::new(),
                provenance: None,
                created_at: 0,
                updated_at: 0,
                revision: 0,
            };
            policy::visible(p, &e, g)
        }),
    };
    mutations.iter().all(|m| match m {
        Mutation::Upsert(_) | Mutation::Event(_) => true,
        Mutation::Patch(x) => readable(&x.id),
        Mutation::Delete(x) => readable(&x.id),
        Mutation::Link(l) | Mutation::Unlink(l) => readable(&l.from) && readable(&l.to),
    }) && created.keys().all(|id| readable(id))
}

/// How the risk names a breaking change (`op target`) with its reasons
/// (joined with `"; "`).
fn breaking_risk(change: &str, reasons: &str) -> String {
    format!("breaking: {change} ({reasons})")
}

/// How the risk names a change that loosens enforced declarations, with
/// its reasons (joined with `"; "`).
fn loosening_risk(change: &str, reasons: &str) -> String {
    format!("loosens enforced declarations: {change} ({reasons})")
}

/// Is a change conservative over the current vocabulary? A word, because
/// "not shown" is not "no".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conservativity {
    /// Both runs reached their fixpoint and no added fact is stated purely
    /// in the current vocabulary.
    Conservative,
    /// Some added fact is stated purely in the current vocabulary.
    NotConservative,
    /// Skipped, or a run stopped before its fixpoint: not shown either way.
    #[default]
    Undetermined,
}

/// What a change does to entailment: the facts the closure holds after it
/// and not before (`added`), and the reverse (`removed`).
///
/// Added facts are judged against the base signature: the names of the
/// current schema (object types, interfaces, link types, declared
/// properties, and the classes and relations its rules derive) plus every
/// entity of the current closure, the keywords and every literal. An added
/// fact all of whose terms are in the base signature says something new in
/// the old words; the change is conservative when there is none.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Consequences {
    pub added: usize,
    pub removed: usize,
    /// True only when shown: false when skipped or when either run stopped
    /// before its fixpoint (see `verdict`).
    pub conservative: bool,
    #[serde(default)]
    pub verdict: Conservativity,
    /// Added facts stated purely in the current vocabulary.
    pub new_over_existing_vocabulary: usize,
    /// Added facts per rule; asserted facts (a new `extends`, a link type
    /// made transitive) count under `asserted`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_rule: BTreeMap<String, usize>,
    /// The first added facts (at most 20), sorted, each with the rule and
    /// premises that derive it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples_added: Vec<AddedFact>,
    /// The first added facts over the existing vocabulary (at most 20): the
    /// witnesses that the change is not conservative.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub witnesses: Vec<AddedFact>,
    /// The first removed facts (at most 20), sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples_removed: Vec<Fact>,
    /// False when either run stopped before its fixpoint: the counts then
    /// compare two partial closures, and the verdict is undetermined.
    pub fixpoint_reached: bool,
    /// Terms the two runs refused to spell (summed). Facts naming them are
    /// left out of both closures, so the verdict is undetermined.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub refused: usize,
    /// Why the consequences were not computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    pub means: String,
}

impl Consequences {
    /// A block that says why it holds nothing.
    pub fn skipped(reason: impl Into<String>, means: &str) -> Self {
        Self { skipped: Some(reason.into()), means: means.to_string(), ..Default::default() }
    }
}

/// What a schema plan's consequences mean.
pub const SCHEMA_CONSEQUENCES_MEANS: &str = "Facts the reasoner derives (or the schema asserts) under the planned \
     schema and not under the current one, and the reverse, over the graph as it stands now and as the planner may \
     see it; migrations are not applied, their data edits are counted under `migration`. Derived facts are the \
     engine's opinion, not a checker's verdict. `conservative` means no added fact is stated purely in the current \
     vocabulary; it is shown only when both runs reached a fixpoint. Asserted state and property facts are left out: \
     the graph is the same, and only what the rules read differs.";

/// The shape delta of a stored plan: computed per reader, like its consequences.
pub const STORED_SHAPES: &str = "shape results are computed for each reader, as that reader may see the graph: \
     plan the change set (or read the proposal) to see them";

/// Why a stored proposal's plan holds no consequences.
pub const STORED_CONSEQUENCES: &str = "consequences are computed for each reader, as that reader may see the graph, \
     and are not stored with a proposal: read an open proposal to see them";

/// What an action plan's consequences mean.
pub const ACTION_CONSEQUENCES_MEANS: &str = "Facts the reasoner derives (or the store asserts) after this action's \
     mutations, staged on a fork, and not before, and the reverse, as the planner may see them. Derived facts are \
     the engine's opinion, not a checker's verdict. `conservative` uses the schema-plan definition (no added fact \
     stated purely in the current vocabulary); for data edits it is rarely meaningful, because a new link or state \
     between existing entities is such a fact by construction.";

/// Asserted facts above this many skip the consequences of a plan.
pub const MAX_CONSEQUENCE_FACTS: usize = 500_000;

/// Samples kept per list.
const CONSEQUENCE_SAMPLES: usize = 20;

/// A delete and a put in one section that look like one renamed definition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LikelyRename {
    /// `object_types`, `link_types` or `properties`.
    pub section: String,
    /// The deleted definition (`issue.sev` for a property).
    pub from: String,
    /// The new definition.
    pub to: String,
    /// 0.3 × name similarity + 0.7 × structural similarity, in [0, 1].
    pub score: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
}

/// Pairs scoring below this are not reported.
const RENAME_THRESHOLD: f64 = 0.6;

/// Link types and properties carry only coarse structure (equal endpoints,
/// equal type), which almost any pair shares: below this name similarity
/// the structure is not counted and the name alone scores the pair.
const COARSE_NAME_FLOOR: f64 = 0.6;

/// One stored schema version.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemaVersion {
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    pub ts: i64,
    pub at: String,
    pub actor: String,
    #[serde(default)]
    pub request_id: String,
    /// `config` (first open), `import` (schema files changed), `api`,
    /// `proposal`, `revert` or `undo`.
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<String>,
    #[serde(default)]
    pub changes: Vec<SchemaChange>,
    #[serde(default)]
    pub diff: SchemaDiff,
    #[serde(default)]
    pub breaking: bool,
    #[serde(default)]
    pub migration: MigrationSummary,
    /// The complete schema document of this version.
    pub schema: Schema,
}

/// A version without its document, for listings.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemaVersionInfo {
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    pub ts: i64,
    pub at: String,
    pub actor: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<String>,
    pub breaking: bool,
    pub changes: usize,
    pub diff: Vec<String>,
    pub migration: MigrationSummary,
}

impl From<&SchemaVersion> for SchemaVersionInfo {
    fn from(v: &SchemaVersion) -> Self {
        Self {
            version: v.version,
            parent: v.parent,
            ts: v.ts,
            at: v.at.clone(),
            actor: v.actor.clone(),
            source: v.source.clone(),
            message: v.message.clone(),
            proposal: v.proposal.clone(),
            breaking: v.breaking,
            changes: v.changes.len(),
            diff: v.diff.summary(),
            migration: v.migration.clone(),
        }
    }
}

/// Result of applying a change set.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemaApplied {
    pub version: SchemaVersionInfo,
    pub plan: SchemaPlan,
    pub revision: u64,
}

/// Status of the live schema.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemaStatus {
    pub version: u64,
    pub mode: SchemaMode,
    pub name: String,
    pub object_types: usize,
    pub link_types: usize,
    pub interfaces: usize,
    pub action_types: usize,
    pub rules: usize,
    #[serde(default)]
    pub shapes: usize,
    #[serde(default)]
    pub automations: usize,
    pub metrics: usize,
    pub governance: Governance,
    /// Why changed schema files were not imported on open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_error: Option<String>,
}

// ── pure schema edits ────────────────────────────────────────────────────

impl SchemaChange {
    pub fn op(&self) -> &'static str {
        match self {
            SchemaChange::PutObjectType { .. } => "put_object_type",
            SchemaChange::DeleteObjectType { .. } => "delete_object_type",
            SchemaChange::RenameObjectType { .. } => "rename_object_type",
            SchemaChange::PutProperty { .. } => "put_property",
            SchemaChange::DeleteProperty { .. } => "delete_property",
            SchemaChange::RenameProperty { .. } => "rename_property",
            SchemaChange::PutLinkType { .. } => "put_link_type",
            SchemaChange::DeleteLinkType { .. } => "delete_link_type",
            SchemaChange::RenameLinkType { .. } => "rename_link_type",
            SchemaChange::PutInterface { .. } => "put_interface",
            SchemaChange::DeleteInterface { .. } => "delete_interface",
            SchemaChange::PutActionType { .. } => "put_action_type",
            SchemaChange::DeleteActionType { .. } => "delete_action_type",
            SchemaChange::PutRule { .. } => "put_rule",
            SchemaChange::DeleteRule { .. } => "delete_rule",
            SchemaChange::PutShape { .. } => "put_shape",
            SchemaChange::DeleteShape { .. } => "delete_shape",
            SchemaChange::PutAutomation { .. } => "put_automation",
            SchemaChange::DeleteAutomation { .. } => "delete_automation",
            SchemaChange::PutMetric { .. } => "put_metric",
            SchemaChange::DeleteMetric { .. } => "delete_metric",
            SchemaChange::PutGlossaryTerm { .. } => "put_glossary_term",
            SchemaChange::DeleteGlossaryTerm { .. } => "delete_glossary_term",
            SchemaChange::SetAnalysis { .. } => "set_analysis",
        }
    }

    /// What the change is about: `issue`, `issue.priority`, `owns`, `rules.x`.
    pub fn target(&self) -> String {
        match self {
            SchemaChange::PutObjectType { name, .. }
            | SchemaChange::DeleteObjectType { name, .. }
            | SchemaChange::PutLinkType { name, .. }
            | SchemaChange::DeleteLinkType { name, .. }
            | SchemaChange::PutInterface { name, .. }
            | SchemaChange::DeleteInterface { name }
            | SchemaChange::PutActionType { name, .. }
            | SchemaChange::DeleteActionType { name }
            | SchemaChange::DeleteRule { name }
            | SchemaChange::PutShape { name, .. }
            | SchemaChange::DeleteShape { name }
            | SchemaChange::PutAutomation { name, .. }
            | SchemaChange::DeleteAutomation { name }
            | SchemaChange::PutMetric { name, .. }
            | SchemaChange::DeleteMetric { name } => name.clone(),
            SchemaChange::RenameObjectType { from, to } | SchemaChange::RenameLinkType { from, to } => {
                format!("{from} → {to}")
            }
            SchemaChange::PutProperty { object_type, name, .. }
            | SchemaChange::DeleteProperty { object_type, name, .. } => format!("{object_type}.{name}"),
            SchemaChange::RenameProperty { object_type, from, to } => format!("{object_type}.{from} → {to}"),
            SchemaChange::PutRule { def } => def.name.clone(),
            SchemaChange::PutGlossaryTerm { section, word, .. }
            | SchemaChange::DeleteGlossaryTerm { section, word } => {
                format!("{}.{word}", section_name(*section))
            }
            SchemaChange::SetAnalysis { .. } => "analysis".into(),
        }
    }

    /// Does this change declare something the typed ontology added (see
    /// [`Schema::uses_typed_features`]), or carry a migration that does
    /// ([`Migration::uses_typed_features`])? A build before it would drop
    /// those fields from any stored document holding the change.
    pub fn uses_typed_features(&self) -> bool {
        let declares = match self {
            SchemaChange::PutObjectType { def, .. } => def.uses_typed_features(),
            SchemaChange::PutProperty { def, .. } => def.uses_typed_features(),
            SchemaChange::PutLinkType { def, .. } => def.uses_typed_features(),
            SchemaChange::PutInterface { def, .. } => def.uses_typed_features(),
            SchemaChange::PutShape { def, .. } => def.uses_typed_features(),
            _ => false,
        };
        declares || self.migrations().iter().any(Migration::uses_typed_features)
    }

    fn migrations(&self) -> &[Migration] {
        match self {
            SchemaChange::PutObjectType { migrations, .. }
            | SchemaChange::DeleteObjectType { migrations, .. }
            | SchemaChange::PutProperty { migrations, .. }
            | SchemaChange::DeleteProperty { migrations, .. }
            | SchemaChange::PutLinkType { migrations, .. }
            | SchemaChange::DeleteLinkType { migrations, .. } => migrations,
            _ => &[],
        }
    }
}

fn section_name(s: GlossarySection) -> &'static str {
    match s {
        GlossarySection::Kinds => "glossary.kinds",
        GlossarySection::Relations => "glossary.relations",
        GlossarySection::Dimensions => "glossary.dimensions",
    }
}

/// `[a-z][a-z0-9_]*`, at most 64 characters.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn check_new_name(what: &str, name: &str) -> std::result::Result<(), String> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(format!("{what} name '{name}' must match [a-z][a-z0-9_]* (at most 64 characters)"))
    }
}

/// The type or interface other than `object_type` itself that declares
/// property `name` for `object_type` or for a kind below it: an ancestor, an
/// interface of its chain, or a subtype or implementer that declares it.
fn name_held(s: &Schema, object_type: &str, name: &str) -> Option<String> {
    let chain = s.type_chain(object_type);
    let ancestor = chain.iter().skip(1).find(|t| t.properties.contains_key(name)).map(|t| t.name.clone());
    let interface = || {
        chain
            .iter()
            .flat_map(|t| t.implements.iter())
            .find(|i| s.interfaces.get(*i).is_some_and(|i| i.properties.contains_key(name)))
            .cloned()
    };
    let below = || {
        s.object_types
            .iter()
            .find(|(k, t)| k.as_str() != object_type && s.kind_is(k, object_type) && t.properties.contains_key(name))
            .map(|(k, _)| k.clone())
    };
    ancestor.or_else(interface).or_else(below)
}

/// Apply `changes` to a copy of `base` and compile the result.
/// Glossary words that name an object type or link type the changes delete
/// (and that no later change put back) go with it: a word for a deleted
/// definition names nothing. Words the changes delete themselves are gone
/// already; words for other definitions stay.
fn forget_deleted_words(base: &Schema, s: &mut Schema, changes: &[SchemaChange]) {
    let mut kinds: BTreeSet<&str> = BTreeSet::new();
    let mut rels: BTreeSet<String> = BTreeSet::new();
    for c in changes {
        match c {
            SchemaChange::DeleteObjectType { name, .. } => {
                kinds.insert(name);
            }
            SchemaChange::DeleteLinkType { name, .. } => {
                rels.insert(name.clone());
                rels.extend(base.link_types.get(name).and_then(|lt| lt.inverse.clone()));
            }
            _ => {}
        }
    }
    if kinds.is_empty() && rels.is_empty() {
        return;
    }
    let gone_kind = |k: &str| kinds.contains(k) && !s.is_type_or_interface(k);
    let kept: BTreeMap<String, String> =
        s.glossary.kinds.iter().filter(|(_, k)| !gone_kind(k)).map(|(w, k)| (w.clone(), k.clone())).collect();
    s.glossary.kinds = kept;
    // (The schema is not compiled yet: its inverse index is stale, so names
    // are looked up in the link types themselves.)
    let gone_rel = |r: &str| {
        let bare = r.strip_prefix('^').unwrap_or(r);
        rels.contains(bare) && !s.link_types.iter().any(|(n, lt)| n == bare || lt.inverse.as_deref() == Some(bare))
    };
    let kept: BTreeMap<String, String> =
        s.glossary.relations.iter().filter(|(_, r)| !gone_rel(r)).map(|(w, r)| (w.clone(), r.clone())).collect();
    s.glossary.relations = kept;
}

pub fn apply_changes(base: &Schema, changes: &[SchemaChange]) -> std::result::Result<Schema, Vec<String>> {
    let mut s = base.clone();
    let mut errors = Vec::new();
    for (i, c) in changes.iter().enumerate() {
        if let Err(e) = apply_one(&mut s, c) {
            errors.push(format!("change {} ({} {}): {e}", i + 1, c.op(), c.target()));
        }
    }
    forget_deleted_words(base, &mut s, changes);
    if errors.is_empty()
        && let Err(e) = s.compile()
    {
        errors.push(match e {
            Error::Config(m) => m,
            other => other.to_string(),
        });
    }
    // Two object types syncing the same table would read every row twice.
    // Only a clash the changes create is refused, so an older schema that
    // has one can still change elsewhere.
    let before = synced_tables(base);
    for ((source, table), types) in synced_tables(&s) {
        if types.len() > 1 && before.get(&(source.clone(), table.clone())) != Some(&types) {
            errors.push(format!(
                "object types {} all sync {source} table {table}: one object type per table (rename the existing type instead)",
                types.join(", ")
            ));
        }
    }
    if errors.is_empty() { Ok(s) } else { Err(errors) }
}

/// Object types that sync rows, by the `(source, table)` they read.
fn synced_tables(s: &Schema) -> BTreeMap<(String, String), Vec<String>> {
    let mut out: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for ty in s.object_types.values() {
        if let Some(b) = ty.backing.as_ref().filter(|b| b.sync) {
            out.entry((b.source.clone(), b.table.clone())).or_default().push(ty.name.clone());
        }
    }
    out
}

pub(crate) fn apply_one(s: &mut Schema, c: &SchemaChange) -> std::result::Result<(), String> {
    match c {
        SchemaChange::PutObjectType { name, def, .. } => {
            if !s.object_types.contains_key(name) {
                check_new_name("object type", name)?;
                if s.interfaces.contains_key(name) {
                    return Err(format!("{name} is an interface"));
                }
            }
            let mut d = def.clone();
            d.name = name.clone();
            s.object_types.insert(name.clone(), d);
        }
        SchemaChange::DeleteObjectType { name, .. } => {
            s.object_types.remove(name).ok_or_else(|| format!("unknown object type {name}"))?;
        }
        SchemaChange::RenameObjectType { from, to } => {
            check_new_name("object type", to)?;
            if s.is_type_or_interface(to) {
                return Err(format!("{to} already exists"));
            }
            let mut def = s.object_types.remove(from).ok_or_else(|| format!("unknown object type {from}"))?;
            def.name = to.clone();
            s.object_types.insert(to.clone(), def);
            rewrite_kind(s, from, to);
        }
        SchemaChange::PutProperty { object_type, name, def, .. } => {
            let ty = s.object_types.get_mut(object_type).ok_or_else(|| format!("unknown object type {object_type}"))?;
            if !ty.properties.contains_key(name) {
                check_new_name("property", name)?;
            }
            ty.properties.insert(name.clone(), def.clone());
        }
        SchemaChange::DeleteProperty { object_type, name, .. } => {
            let ty = s.object_types.get_mut(object_type).ok_or_else(|| format!("unknown object type {object_type}"))?;
            if ty.properties.remove(name).is_none() {
                return Err(format!("{object_type} does not declare property {name}"));
            }
            if let Some(b) = &mut ty.backing {
                b.properties.remove(name);
            }
            drop_unique_tuples(s, object_type, name);
        }
        SchemaChange::RenameProperty { object_type, from, to } => {
            check_new_name("property", to)?;
            if s.object_types.get(object_type).is_some_and(|t| t.properties.contains_key(to)) {
                return Err(format!("{object_type} already declares {to}"));
            }
            // The renamed values would land on a name the objects already
            // have, overwriting what they hold there, and pass a unique
            // tuple over it unjudged.
            if let Some(owner) = name_held(s, object_type, to) {
                return Err(format!("{object_type} already has {to} (declared by {owner})"));
            }
            let ty = s.object_types.get_mut(object_type).ok_or_else(|| format!("unknown object type {object_type}"))?;
            let def = ty.properties.remove(from).ok_or_else(|| format!("{object_type} does not declare {from}"))?;
            ty.properties.insert(to.clone(), def);
            if let Some(b) = &mut ty.backing
                && let Some(column) = b.properties.remove(from)
            {
                b.properties.insert(to.clone(), column);
            }
            for u in ty.constraints.unique.iter_mut().filter(|u| *u == from) {
                *u = to.clone();
            }
            let renamed = |v: &mut Option<String>| {
                if v.as_deref() == Some(from.as_str()) {
                    *v = Some(to.clone());
                }
            };
            for d in ty.derived.values_mut() {
                renamed(&mut d.sum);
                renamed(&mut d.avg);
                renamed(&mut d.min);
                renamed(&mut d.max);
            }
            let kinds: Vec<String> = s.object_types.keys().filter(|k| s.kind_is(k, object_type)).cloned().collect();
            rename_unique_members(s, object_type, &kinds, from, to);
            for m in s.metrics.values_mut() {
                if m.kind.as_ref().is_some_and(|k| kinds.contains(k)) {
                    renamed(&mut m.property);
                }
            }
            let (old_path, new_path) = (format!("prop.{from}"), format!("prop.{to}"));
            // When no other type or interface still declares the old name, every
            // reader of it meant this property and follows the rename.
            let still_declared = s.object_types.values().any(|t| t.properties.contains_key(from))
                || s.interfaces.values().any(|i| i.properties.contains_key(from));
            for r in &mut s.rules {
                rename_prop_atoms(r, &kinds, still_declared, &old_path, &new_path);
            }
            let ours = |sh: &Shape| !still_declared || sh.target.as_ref().is_some_and(|t| kinds.contains(t));
            for sh in s.shapes.values_mut().filter(|sh| ours(sh)) {
                for p in sh.properties.iter_mut().filter(|p| p.path == old_path) {
                    p.path = new_path.clone();
                }
                for i in sh.ignored_properties.iter_mut().filter(|i| *i == from) {
                    *i = to.clone();
                }
            }
            for a in s.automations.values_mut() {
                a.rename_prop(&kinds, still_declared, from, to);
            }
        }
        SchemaChange::PutLinkType { name, def, .. } => {
            if !s.link_types.contains_key(name) {
                check_new_name("link type", name)?;
            }
            let mut d = def.clone();
            d.name = name.clone();
            s.link_types.insert(name.clone(), d);
        }
        SchemaChange::DeleteLinkType { name, .. } => {
            s.link_types.remove(name).ok_or_else(|| format!("unknown link type {name}"))?;
            for b in s.object_types.values_mut().filter_map(|t| t.backing.as_mut()) {
                b.links.remove(name);
            }
        }
        SchemaChange::RenameLinkType { from, to } => {
            check_new_name("link type", to)?;
            if s.resolve_rel(to).is_some() {
                return Err(format!("relation {to} already exists"));
            }
            let mut def = s.link_types.remove(from).ok_or_else(|| format!("unknown link type {from}"))?;
            def.name = to.clone();
            s.link_types.insert(to.clone(), def);
            rewrite_rel(s, from, to);
        }
        SchemaChange::PutInterface { name, def } => {
            if !s.interfaces.contains_key(name) {
                check_new_name("interface", name)?;
            }
            let mut d = def.clone();
            d.name = name.clone();
            s.interfaces.insert(name.clone(), d);
        }
        SchemaChange::DeleteInterface { name } => {
            s.interfaces.remove(name).ok_or_else(|| format!("unknown interface {name}"))?;
        }
        SchemaChange::PutActionType { name, def } => {
            if !s.action_types.contains_key(name) {
                check_new_name("action type", name)?;
            }
            let mut d = def.clone();
            d.name = name.clone();
            s.action_types.insert(name.clone(), d);
        }
        SchemaChange::DeleteActionType { name } => {
            s.action_types.remove(name).ok_or_else(|| format!("unknown action type {name}"))?;
        }
        SchemaChange::PutRule { def } => {
            if def.name.is_empty() {
                return Err("rule needs a name".into());
            }
            match s.rules.iter_mut().find(|r| r.name == def.name) {
                Some(r) => *r = def.clone(),
                None => {
                    check_new_name("rule", &def.name)?;
                    s.rules.push(def.clone());
                }
            }
        }
        SchemaChange::DeleteRule { name } => {
            let before = s.rules.len();
            s.rules.retain(|r| &r.name != name);
            if s.rules.len() == before {
                return Err(format!("unknown rule {name}"));
            }
        }
        SchemaChange::PutShape { name, def } => {
            if !s.shapes.contains_key(name) {
                check_new_name("shape", name)?;
            }
            s.shapes.insert(name.clone(), def.clone());
        }
        SchemaChange::DeleteShape { name } => {
            s.shapes.remove(name).ok_or_else(|| format!("unknown shape {name}"))?;
        }
        SchemaChange::PutAutomation { name, def } => {
            if !s.automations.contains_key(name) {
                check_new_name("automation", name)?;
            }
            s.automations.insert(name.clone(), def.clone());
        }
        SchemaChange::DeleteAutomation { name } => {
            s.automations.remove(name).ok_or_else(|| format!("unknown automation {name}"))?;
        }
        SchemaChange::PutMetric { name, def } => {
            if !s.metrics.contains_key(name) {
                check_new_name("metric", name)?;
            }
            let mut d = def.clone();
            d.name = name.clone();
            s.metrics.insert(name.clone(), d);
        }
        SchemaChange::DeleteMetric { name } => {
            s.metrics.remove(name).ok_or_else(|| format!("unknown metric {name}"))?;
        }
        SchemaChange::PutGlossaryTerm { section, word, target } => {
            let word = word.trim().to_lowercase();
            if word.is_empty() || target.is_empty() {
                return Err("glossary terms need a word and a target".into());
            }
            glossary_map(s, *section).insert(word, target.clone());
        }
        SchemaChange::DeleteGlossaryTerm { section, word } => {
            let word = word.trim().to_lowercase();
            if glossary_map(s, *section).remove(&word).is_none() {
                return Err(format!("{} has no term '{word}'", section_name(*section)));
            }
        }
        SchemaChange::SetAnalysis { def } => s.analysis = def.clone(),
    }
    Ok(())
}

/// After `object_type.from` is renamed to `to`: rename the member in the
/// enforced `unique` tuples of the type and of each descendant in `kinds`
/// that inherits the property from it (one that declares `from` itself, or
/// inherits it from a type in between, keeps its own), as the measured
/// `constraints.unique` of the type follows the rename.
fn rename_unique_members(s: &mut Schema, object_type: &str, kinds: &[String], from: &str, to: &str) {
    let inherits = |k: &str| {
        s.type_chain(k).iter().take_while(|t| t.name != object_type).all(|t| !t.properties.contains_key(from))
    };
    let follow: Vec<String> = kinds.iter().filter(|k| inherits(k)).cloned().collect();
    for k in follow {
        let Some(ty) = s.object_types.get_mut(&k) else { continue };
        for member in ty.unique.iter_mut().flatten().filter(|m| *m == from) {
            *member = to.to_string();
        }
    }
}

/// After `object_type.name` is deleted: drop the enforced `unique` tuples
/// that name it on the type and on each descendant where the name no longer
/// resolves (a tuple cannot name a property its type lacks; the plan warns
/// and names the dropped tuple).
fn drop_unique_tuples(s: &mut Schema, object_type: &str, name: &str) {
    let lost: Vec<String> =
        s.object_types.keys().filter(|k| s.kind_is(k, object_type) && s.prop_def(k, name).is_none()).cloned().collect();
    for k in lost {
        if let Some(ty) = s.object_types.get_mut(&k) {
            ty.unique.retain(|tuple| !tuple.iter().any(|m| m == name));
        }
    }
}

fn glossary_map(s: &mut Schema, section: GlossarySection) -> &mut BTreeMap<String, String> {
    match section {
        GlossarySection::Kinds => &mut s.glossary.kinds,
        GlossarySection::Relations => &mut s.glossary.relations,
        GlossarySection::Dimensions => &mut s.glossary.dimensions,
    }
}

/// Rename `prop.<from>` atoms of a Horn rule's body to `new_pred` where they
/// read a property of one of `kinds`: the subject is typed as one of them in
/// the body (`[?v, "a", kind]`) or is an id of one of them. With
/// `still_declared` false no other type declares the old name, so every
/// `old_pred` atom is renamed. Heads cannot hold property atoms.
fn rename_prop_atoms(r: &mut Rule, kinds: &[String], still_declared: bool, old_pred: &str, new_pred: &str) {
    let typed: BTreeSet<String> = r
        .when
        .iter()
        .filter(|a| a.len() == 3 && a[1].as_str() == Some("a"))
        .filter(|a| a[2].as_str().is_some_and(|k| kinds.iter().any(|x| x == k)))
        .filter_map(|a| a[0].as_str().map(str::to_string))
        .collect();
    for atom in r.when.iter_mut().filter(|a| a.len() == 3 && a[1].as_str() == Some(old_pred)) {
        let subject = atom[0].as_str().unwrap_or_default();
        let of_kind = subject.split_once(':').is_some_and(|(k, _)| kinds.iter().any(|x| x == k));
        if !still_declared || typed.contains(subject) || of_kind {
            atom[1] = Value::String(new_pred.to_string());
        }
    }
}

/// Point every reference to kind `from` at `to`.
fn rewrite_kind(s: &mut Schema, from: &str, to: &str) {
    let swap = |v: &mut String| {
        if v == from {
            *v = to.to_string();
        }
    };
    for t in s.object_types.values_mut() {
        if let Some(e) = &mut t.extends {
            swap(e);
        }
        for d in t.derived.values_mut() {
            if let Some(k) = &mut d.kind {
                swap(k);
            }
        }
    }
    for lt in s.link_types.values_mut() {
        lt.from.iter_mut().for_each(swap);
        lt.to.iter_mut().for_each(swap);
    }
    s.glossary.kinds.values_mut().for_each(swap);
    for a in s.action_types.values_mut() {
        for p in a.parameters.values_mut() {
            p.kinds.iter_mut().for_each(swap);
        }
        for e in &mut a.effects {
            if let Some(c) = &mut e.create {
                swap(&mut c.kind);
            }
        }
    }
    for m in s.metrics.values_mut() {
        if let Some(k) = &mut m.kind {
            swap(k);
        }
    }
    for a in s.automations.values_mut() {
        a.rename_kind(from, to);
    }
    // Horn rules name kinds as the object of `a`.
    let swap_value = |v: &mut Value| {
        if v.as_str() == Some(from) {
            *v = Value::String(to.to_string());
        }
    };
    // Entities of the renamed kind move from `from:<key>` to `to:<key>`, so
    // rules and shapes that name one by id follow it.
    let prefix = format!("{from}:");
    let swap_id = |v: &mut String| {
        if let Some(key) = v.strip_prefix(&prefix) {
            *v = format!("{to}:{key}");
        }
    };
    let swap_id_value = |v: &mut Value| {
        if let Value::String(id) = v {
            swap_id(id);
        }
    };
    for r in &mut s.rules {
        for atom in r.when.iter_mut().chain(std::iter::once(&mut r.then)) {
            if atom.len() != 3 {
                continue;
            }
            let pred = atom[1].as_str().unwrap_or_default();
            let literal_object = pred == "a" || pred == "state" || pred.starts_with("prop.");
            if pred == "a" {
                swap_value(&mut atom[2]);
            }
            swap_id_value(&mut atom[0]);
            if !literal_object {
                swap_id_value(&mut atom[2]);
            }
        }
    }
    for sh in s.shapes.values_mut() {
        if let Some(t) = &mut sh.target {
            swap(t);
        }
        sh.target_ids.iter_mut().for_each(swap_id);
        for p in &mut sh.properties {
            if let Some(c) = &mut p.class {
                swap(c);
            }
            if matches!(ShapePath::parse(&p.path), ShapePath::Relations(_))
                && let Some(v) = &mut p.has_value
            {
                swap_id_value(v);
            }
        }
    }
}

/// Point every reference to relation `from` at `to` (also `^from` and the
/// segments of dimension paths such as `assigned_to.member_of`).
fn rewrite_rel(s: &mut Schema, from: &str, to: &str) {
    let step = |v: &mut String| {
        if v == from {
            *v = to.to_string();
        } else if v.strip_prefix('^') == Some(from) {
            *v = format!("^{to}");
        }
    };
    let path = |v: &mut String| {
        if v.contains('.') || v == from || v.strip_prefix('^') == Some(from) {
            let parts: Vec<String> = v
                .split('.')
                .map(|p| {
                    let mut p = p.to_string();
                    step(&mut p);
                    p
                })
                .collect();
            *v = parts.join(".");
        }
    };
    for r in &mut s.rules {
        r.chain.iter_mut().for_each(step);
        for atom in r.when.iter_mut().chain(std::iter::once(&mut r.then)) {
            if let Some(Value::String(pred)) = atom.get_mut(1) {
                step(pred);
            }
        }
    }
    for sh in s.shapes.values_mut() {
        sh.target_subjects_of.iter_mut().chain(sh.target_objects_of.iter_mut()).for_each(step);
        for p in &mut sh.properties {
            if matches!(ShapePath::parse(&p.path), ShapePath::Relations(_)) {
                path(&mut p.path);
            }
        }
    }
    for i in s.interfaces.values_mut() {
        i.links.iter_mut().for_each(step);
    }
    s.glossary.relations.values_mut().for_each(step);
    s.glossary.dimensions.values_mut().for_each(path);
    for t in s.object_types.values_mut() {
        t.constraints.required_links.iter_mut().for_each(step);
        for d in t.derived.values_mut() {
            if let Some(c) = &mut d.count {
                step(c);
            }
            if let Some(o) = &mut d.over {
                step(o);
            }
        }
    }
    for m in s.metrics.values_mut() {
        m.dimensions.values_mut().for_each(path);
    }
    for a in s.automations.values_mut() {
        a.rename_rels(&step);
    }
    let fix_check = |c: &mut Check| {
        if let Some(r) = &mut c.rel {
            step(r);
        }
    };
    for a in s.action_types.values_mut() {
        a.preconditions.iter_mut().for_each(fix_check);
        for e in &mut a.effects {
            if let Some(l) = &mut e.link {
                step(&mut l.rel);
            }
            if let Some(l) = &mut e.unlink {
                step(&mut l.rel);
            }
            if let Some(w) = &mut e.when {
                fix_check(w);
            }
            if let Some(c) = &mut e.create {
                for l in &mut c.links {
                    step(&mut l.rel);
                }
            }
        }
    }
    let a = &mut s.analysis;
    for list in [&mut a.root_cause, &mut a.impact, &mut a.scope, &mut a.containment] {
        list.iter_mut().for_each(step);
    }
    for b in s.object_types.values_mut().filter_map(|t| t.backing.as_mut()) {
        if let Some(column) = b.links.remove(from) {
            b.links.insert(to.to_string(), column);
        }
    }
}

// ── diffs ────────────────────────────────────────────────────────────────

fn entries<T: Serialize>(m: &BTreeMap<String, T>) -> BTreeMap<String, Value> {
    m.iter().map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null))).collect()
}

fn sections(s: &Schema) -> Vec<(&'static str, BTreeMap<String, Value>)> {
    let strings = |m: &BTreeMap<String, String>| -> BTreeMap<String, Value> {
        m.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect()
    };
    vec![
        ("object_types", entries(&s.object_types)),
        ("link_types", entries(&s.link_types)),
        ("interfaces", entries(&s.interfaces)),
        ("action_types", entries(&s.action_types)),
        ("metrics", entries(&s.metrics)),
        ("rules", s.rules.iter().map(|r| (r.name.clone(), serde_json::to_value(r).unwrap_or(Value::Null))).collect()),
        ("shapes", entries(&s.shapes)),
        ("automations", entries(&s.automations)),
        ("glossary.kinds", strings(&s.glossary.kinds)),
        ("glossary.relations", strings(&s.glossary.relations)),
        ("glossary.dimensions", strings(&s.glossary.dimensions)),
        ("analysis", BTreeMap::from([("analysis".to_string(), serde_json::to_value(&s.analysis).unwrap_or_default())])),
    ]
}

/// Fields that differ between two definitions; one level deeper for maps of
/// named members (`properties.priority`, `parameters.item`).
fn changed_fields(a: &Value, b: &Value) -> Vec<String> {
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else { return Vec::new() };
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    let mut out = Vec::new();
    for k in keys {
        let (x, y) = (a.get(k), b.get(k));
        if x == y {
            continue;
        }
        let nested = matches!(k.as_str(), "properties" | "parameters" | "derived");
        match (x.and_then(Value::as_object), y.and_then(Value::as_object)) {
            (Some(xm), Some(ym)) if nested => {
                let sub: BTreeSet<&String> = xm.keys().chain(ym.keys()).collect();
                for s in sub {
                    if xm.get(s) != ym.get(s) {
                        out.push(format!("{k}.{s}"));
                    }
                }
            }
            _ if nested => {
                let empty = Map::new();
                let xm = x.and_then(Value::as_object).unwrap_or(&empty);
                let ym = y.and_then(Value::as_object).unwrap_or(&empty);
                let sub: BTreeSet<&String> = xm.keys().chain(ym.keys()).collect();
                out.extend(sub.into_iter().map(|s| format!("{k}.{s}")));
            }
            _ => out.push(k.clone()),
        }
    }
    out
}

/// Every definition that differs between `a` and `b`.
pub fn diff(a: &Schema, b: &Schema) -> SchemaDiff {
    let mut out = Vec::new();
    for ((section, am), (_, bm)) in sections(a).into_iter().zip(sections(b)) {
        let names: BTreeSet<&String> = am.keys().chain(bm.keys()).collect();
        for name in names {
            let (x, y) = (am.get(name), bm.get(name));
            let entry = match (x, y) {
                (None, Some(after)) => DiffEntry {
                    section: section.into(),
                    name: name.clone(),
                    change: DiffKind::Added,
                    fields: Vec::new(),
                    before: None,
                    after: Some(after.clone()),
                },
                (Some(before), None) => DiffEntry {
                    section: section.into(),
                    name: name.clone(),
                    change: DiffKind::Removed,
                    fields: Vec::new(),
                    before: Some(before.clone()),
                    after: None,
                },
                (Some(before), Some(after)) if before != after => DiffEntry {
                    section: section.into(),
                    name: name.clone(),
                    change: DiffKind::Modified,
                    fields: changed_fields(before, after),
                    before: Some(before.clone()),
                    after: Some(after.clone()),
                },
                _ => continue,
            };
            out.push(entry);
        }
    }
    SchemaDiff { entries: out }
}

/// The changes that turn `a` into `b` (puts for added and modified
/// definitions, deletes for removed ones; no migrations).
pub fn changes_between(a: &Schema, b: &Schema) -> Vec<SchemaChange> {
    let mut out = Vec::new();
    for e in diff(a, b).entries {
        let removed = e.change == DiffKind::Removed;
        let name = e.name.clone();
        let c = match e.section.as_str() {
            "object_types" if removed => SchemaChange::DeleteObjectType { name, migrations: Vec::new() },
            "object_types" => {
                SchemaChange::PutObjectType { def: b.object_types[&name].clone(), name, migrations: Vec::new() }
            }
            "link_types" if removed => SchemaChange::DeleteLinkType { name, migrations: Vec::new() },
            "link_types" => {
                SchemaChange::PutLinkType { def: b.link_types[&name].clone(), name, migrations: Vec::new() }
            }
            "interfaces" if removed => SchemaChange::DeleteInterface { name },
            "interfaces" => SchemaChange::PutInterface { def: b.interfaces[&name].clone(), name },
            "action_types" if removed => SchemaChange::DeleteActionType { name },
            "action_types" => SchemaChange::PutActionType { def: b.action_types[&name].clone(), name },
            "metrics" if removed => SchemaChange::DeleteMetric { name },
            "metrics" => SchemaChange::PutMetric { def: b.metrics[&name].clone(), name },
            "shapes" if removed => SchemaChange::DeleteShape { name },
            "shapes" => SchemaChange::PutShape { def: b.shapes[&name].clone(), name },
            "automations" if removed => SchemaChange::DeleteAutomation { name },
            "automations" => SchemaChange::PutAutomation { def: b.automations[&name].clone(), name },
            "rules" if removed => SchemaChange::DeleteRule { name },
            "rules" => match b.rules.iter().find(|r| r.name == name) {
                Some(r) => SchemaChange::PutRule { def: r.clone() },
                None => continue,
            },
            "analysis" => SchemaChange::SetAnalysis { def: b.analysis.clone() },
            g => {
                let section = match g {
                    "glossary.kinds" => GlossarySection::Kinds,
                    "glossary.relations" => GlossarySection::Relations,
                    _ => GlossarySection::Dimensions,
                };
                if removed {
                    SchemaChange::DeleteGlossaryTerm { section, word: name }
                } else {
                    let target = e.after.as_ref().and_then(Value::as_str).unwrap_or_default().to_string();
                    SchemaChange::PutGlossaryTerm { section, word: name, target }
                }
            }
        };
        out.push(c);
    }
    out
}

/// Stable fingerprint of a schema document (FNV-1a over its JSON).
pub fn fingerprint(s: &Schema) -> String {
    let text = serde_json::to_string(s).unwrap_or_default();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

// ── impact analysis and migration planning ───────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Issue {
    /// The entity's kind is no longer defined.
    UnknownKind,
    /// The entity's state is not allowed.
    BadState(String),
    /// A value no longer fits its property.
    BadValue(String),
    /// A value only a typed rule refuses (`date`, `items`, `min`, `max`),
    /// under a definition whose value rule the change leaves as it was: it
    /// was stored before that rule (an undo or a merge restores such values,
    /// D6), so the change does not break it (a warning).
    LegacyValue(String),
    /// A value of a property that is no longer defined.
    RemovedProperty(String),
    /// A newly required property is missing (warning).
    MissingRequired(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum LinkIssue {
    RemovedRel,
    BadEndpoints,
    Cardinality,
}

/// Normalized migration with resolved selectors and the change it came from.
#[derive(Clone, Debug)]
struct Mig {
    change: Option<usize>,
    m: Migration,
}

#[derive(Default)]
struct Scope {
    kinds: BTreeSet<String>,
    property: Option<String>,
    rels: BTreeSet<String>,
}

#[derive(Default)]
struct Fix {
    delete: bool,
    retype: Option<String>,
    state: Option<String>,
    set: Map<String, Value>,
    /// Properties a rename moved a stored value into, each with the name
    /// it was stored under.
    moved: BTreeMap<String, String>,
}

/// Everything the planner works out for one change set.
pub(crate) struct Planned {
    pub plan: SchemaPlan,
    pub schema: Option<Schema>,
    pub mutations: Vec<Mutation>,
    pub redirects: Vec<(Id, Id)>,
    pub reindex: Vec<String>,
}

fn descendants(base: &Schema, new: &Schema, g: &Graph, name: &str) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    out.insert(name.to_string());
    for k in base.object_types.keys().chain(new.object_types.keys()) {
        if base.kind_is(k, name) || new.kind_is(k, name) {
            out.insert(k.clone());
        }
    }
    for (k, _) in g.kinds() {
        if base.kind_is(k, name) || new.kind_is(k, name) {
            out.insert(k.clone());
        }
    }
    out
}

fn scope_of(base: &Schema, new: &Schema, g: &Graph, c: &SchemaChange) -> Scope {
    let mut s = Scope::default();
    match c {
        SchemaChange::PutObjectType { name, .. } | SchemaChange::DeleteObjectType { name, .. } => {
            s.kinds = descendants(base, new, g, name);
        }
        SchemaChange::RenameObjectType { from, to } => {
            s.kinds = descendants(base, new, g, from);
            s.kinds.extend(descendants(base, new, g, to));
        }
        SchemaChange::PutProperty { object_type, name, .. }
        | SchemaChange::DeleteProperty { object_type, name, .. } => {
            s.kinds = descendants(base, new, g, object_type);
            s.property = Some(name.clone());
        }
        SchemaChange::RenameProperty { object_type, from, .. } => {
            s.kinds = descendants(base, new, g, object_type);
            s.property = Some(from.clone());
        }
        SchemaChange::PutLinkType { name, .. } | SchemaChange::DeleteLinkType { name, .. } => {
            s.rels.insert(name.clone());
        }
        SchemaChange::RenameLinkType { from, .. } => {
            s.rels.insert(from.clone());
        }
        SchemaChange::PutInterface { name, .. } | SchemaChange::DeleteInterface { name } => {
            s.kinds = descendants(base, new, g, name);
            s.kinds.remove(name);
        }
        _ => {}
    }
    s
}

fn normalize(set: &SchemaChangeSet) -> Vec<Mig> {
    let mut out = Vec::new();
    for (i, c) in set.changes.iter().enumerate() {
        let (kind, property, rel): (Option<String>, Option<String>, Option<String>) = match c {
            SchemaChange::PutObjectType { name, .. } | SchemaChange::DeleteObjectType { name, .. } => {
                (Some(name.clone()), None, None)
            }
            SchemaChange::PutProperty { object_type, name, .. }
            | SchemaChange::DeleteProperty { object_type, name, .. } => {
                (Some(object_type.clone()), Some(name.clone()), None)
            }
            SchemaChange::PutLinkType { name, .. } | SchemaChange::DeleteLinkType { name, .. } => {
                (None, None, Some(name.clone()))
            }
            _ => (None, None, None),
        };
        for m in c.migrations() {
            let mut m = m.clone();
            match &mut m {
                Migration::DeleteEntities { kind: k }
                | Migration::Retype { kind: k, .. }
                | Migration::MapStates { kind: k, .. } => {
                    if k.is_none() {
                        *k = kind.clone();
                    }
                }
                Migration::SetDefault { kind: k, property: p, .. }
                | Migration::Convert { kind: k, property: p }
                | Migration::DropValues { kind: k, property: p } => {
                    if k.is_none() {
                        *k = kind.clone();
                    }
                    if p.is_none() {
                        *p = property.clone();
                    }
                }
                Migration::DeleteLinks { rel: r }
                | Migration::MoveLinks { rel: r, .. }
                | Migration::KeepLatest { rel: r } => {
                    if r.is_none() {
                        *r = rel.clone();
                    }
                }
                Migration::Acknowledge { .. } => {}
            }
            out.push(Mig { change: Some(i), m });
        }
    }
    out.extend(set.migrations.iter().cloned().map(|m| Mig { change: None, m }));
    out
}

fn kind_matches(base: &Schema, new: &Schema, kind: &str, selector: Option<&str>) -> bool {
    match selector {
        None => true,
        Some(a) => kind == a || base.kind_is(kind, a) || new.kind_is(kind, a),
    }
}

/// Add `error` to a plan's errors unless it is already there.
fn push_error(errors: &mut Vec<String>, error: Option<String>) {
    if let Some(e) = error
        && !errors.contains(&e)
    {
        errors.push(e);
    }
}

/// The plan error for a `set_default` that writes `value` into `kind.prop`
/// when that kind's definition refuses it. Migrations are replayed without
/// the typed rules (docs/design/TYPED.md D6), so the plan judges the value
/// against every kind it lands in, not only the selector's: a supertype or
/// an interface selector reaches subtypes whose definitions are stricter.
fn default_misfit(new: &Schema, kind: &str, prop: &str, value: &Value) -> Option<String> {
    let def = new.prop_def(kind, prop)?;
    (!def.accepts(value)).then(|| format!("set_default: {value} does not fit {kind}.{prop} ({})", def.expected()))
}

/// A stored value moved by a migration: the entity it was stored on, the
/// value, and whether the definition it was stored under refused it too,
/// by a typed rule only (it was stored before that rule:
/// [`stored_before_rule`]).
type MovedValue<'g> = (&'g Entity, Value, bool);

/// Was `value`, held under `def`, stored before the rule of `def` that
/// refuses it? Only a typed-ontology rule (`date`, `items`, `min`, `max`)
/// can be newer than the data: writes before it were not judged by it, and
/// replays still are not (D6). A value refused by an older rule (a JSON
/// type, an enum value no longer listed after a config-mode change, a
/// pattern) is no such value: the replay refuses it too, so it needs a
/// migration like any other misfit.
fn stored_before_rule(def: &PropertyDef, value: &Value) -> bool {
    !def.accepts(value) && def.accepts_untyped(value)
}

/// Stored values that the retypes and renames among `fixes` move under a
/// definition of the new schema that refuses them, grouped by (stored
/// kind, target kind, target property). A retype or a kind rename moves
/// every value of the entity; a property rename moves one.
fn moved_misfits<'g>(
    base: &Schema,
    new: &Schema,
    g: &'g Graph,
    fixes: &BTreeMap<Id, Fix>,
) -> BTreeMap<(String, String, String), Vec<MovedValue<'g>>> {
    let mut out: BTreeMap<(String, String, String), Vec<MovedValue<'g>>> = BTreeMap::new();
    for (id, f) in fixes {
        let Some(e) = g.get(id).filter(|_| !f.delete) else { continue };
        let kind = f.retype.as_deref().unwrap_or(&e.kind);
        let moved: Vec<&String> = if f.retype.is_some() {
            e.props.keys().filter(|k| !f.set.contains_key(*k)).chain(f.set.keys()).collect()
        } else {
            f.moved.keys().collect()
        };
        for prop in moved {
            let Some(value) = f.set.get(prop).or_else(|| e.props.get(prop)).filter(|v| !v.is_null()) else {
                continue;
            };
            let Some(def) = new.prop_def(kind, prop).filter(|d| !d.accepts(value)) else { continue };
            // It moves on unjudged only when typed rules alone refuse it, where
            // it was stored and where it lands (the replay judges the rest).
            let stored_as = f.moved.get(prop).unwrap_or(prop);
            let stored_before = def.accepts_untyped(value)
                && base.prop_def(&e.kind, stored_as).is_some_and(|d| stored_before_rule(d, value));
            out.entry((e.kind.clone(), kind.to_string(), prop.clone())).or_default().push((
                e,
                value.clone(),
                stored_before,
            ));
        }
    }
    out
}

/// Best-effort conversion of `v` to fit `def`.
fn convert(def: &PropertyDef, v: &Value) -> Option<Value> {
    let s = match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    };
    let out = match def.ty {
        PropType::String | PropType::Text => match v {
            Value::Array(a) => Some(Value::String(a.iter().map(value_text).collect::<Vec<_>>().join(", "))),
            Value::Object(_) => Some(Value::String(v.to_string())),
            _ => s.map(Value::String),
        },
        PropType::Int => s
            .as_deref()
            .and_then(|s| {
                s.parse::<i64>().ok().or_else(|| s.parse::<f64>().ok().filter(|f| f.fract() == 0.0).map(|f| f as i64))
            })
            .map(Value::from),
        PropType::Float => s.as_deref().and_then(|s| s.parse::<f64>().ok()).map(Value::from),
        PropType::Bool => match s.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("true" | "yes" | "1" | "on") => Some(Value::Bool(true)),
            Some("false" | "no" | "0" | "off") => Some(Value::Bool(false)),
            _ => None,
        },
        PropType::Enum => {
            s.and_then(|s| def.values.iter().find(|x| x.eq_ignore_ascii_case(&s)).map(|x| Value::String(x.clone())))
        }
        PropType::Timestamp => match v {
            Value::Number(n) => n.as_i64().map(Value::from),
            _ => s.map(Value::String),
        },
        // As connector coercion does: a date or date-time string, or epoch
        // milliseconds, becomes its UTC calendar day.
        PropType::Date => crate::time::date_of(v).map(Value::String),
        PropType::List => match v {
            Value::Array(_) => Some(v.clone()),
            Value::Null => None,
            other => Some(Value::Array(vec![other.clone()])),
        },
        PropType::Json => Some(v.clone()),
    };
    out.filter(|x| def.accepts(x))
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn link_key(l: &crate::model::Link) -> LinkKey {
    (l.from.clone(), l.rel.clone(), l.to.clone())
}

/// Work out the impact and the migration of `set` against `base` and `g`.
/// Counts cover every object; issue samples name only objects `can_read`
/// accepts (the planner's view, docs/design/TYPED.md D10).
pub(crate) fn plan(
    base: &Schema,
    base_version: u64,
    g: &Graph,
    set: &SchemaChangeSet,
    strict: bool,
    can_read: &dyn Fn(&Entity) -> bool,
) -> Planned {
    let mut plan = SchemaPlan { base_version, ..Default::default() };
    if set.changes.is_empty() {
        plan.errors.push("the change set is empty".into());
        return Planned { plan, schema: None, mutations: Vec::new(), redirects: Vec::new(), reindex: Vec::new() };
    }
    if let Some(expected) = set.expected_version
        && expected != base_version
    {
        plan.errors.push(format!("expected schema version {expected} but the active version is {base_version}"));
    }
    let new = match apply_changes(base, &set.changes) {
        Ok(s) => s,
        Err(errors) => {
            plan.errors.extend(errors);
            return Planned { plan, schema: None, mutations: Vec::new(), redirects: Vec::new(), reindex: Vec::new() };
        }
    };
    plan.diff = diff(base, &new);
    let migs = normalize(set);
    let scopes: Vec<Scope> = set.changes.iter().map(|c| scope_of(base, &new, g, c)).collect();

    // Validate selectors of migrations against the new schema.
    for mg in &migs {
        match &mg.m {
            Migration::Retype { to, .. } if !new.object_types.contains_key(to) => {
                plan.errors.push(format!("retype target {to} is not an object type of the new schema"));
            }
            Migration::MoveLinks { to, .. } if !new.link_types.contains_key(to) => {
                plan.errors.push(format!("move_links target {to} is not a link type of the new schema"));
            }
            Migration::MapStates { kind: Some(k), map, default } => {
                if let Some(ty) = new.object_types.get(k)
                    && !ty.states.is_empty()
                {
                    for s in map.values().chain(default.iter()) {
                        if !ty.states.contains(s) {
                            plan.errors.push(format!("map_states: {s} is not a state of {k}"));
                        }
                    }
                }
            }
            // Judged again per kind it lands in, once the issues are known.
            Migration::SetDefault { kind: Some(k), property: Some(p), value } => {
                push_error(&mut plan.errors, default_misfit(&new, k, p, value));
            }
            Migration::SetDefault { property: None, .. }
            | Migration::Convert { property: None, .. }
            | Migration::DropValues { property: None, .. }
                if mg.change.is_none() =>
            {
                plan.errors.push("set-level value migrations need a property".into());
            }
            Migration::Acknowledge { check: Some(c), .. } if !ACKNOWLEDGE_CHECKS.contains(&c.as_str()) => {
                push_error(
                    &mut plan.errors,
                    Some(format!("acknowledge: unknown check {c} (one of {})", ACKNOWLEDGE_CHECKS.join(", "))),
                );
            }
            _ => {}
        }
    }

    // Entities and links in scope of each change. The counts cover every
    // object; the samples name only objects the planner may read (D10).
    let readable_id = |id: &str| g.get(id).is_some_and(can_read);
    let mut impacts: Vec<ChangeImpact> = Vec::new();
    let mut scoped_entities: HashSet<&str> = HashSet::new();
    let mut scoped_links: HashSet<LinkKey> = HashSet::new();
    let mut links_by_rel: HashMap<&str, Vec<&crate::model::Link>> = HashMap::new();
    let wanted_rels: BTreeSet<&String> = scopes.iter().flat_map(|s| s.rels.iter()).collect();
    if !wanted_rels.is_empty() {
        for l in g.links() {
            if wanted_rels.contains(&l.rel) {
                links_by_rel.entry(l.rel.as_str()).or_default().push(l);
            }
        }
    }
    for (i, (c, sc)) in set.changes.iter().zip(&scopes).enumerate() {
        let mut imp = ChangeImpact {
            index: i,
            op: c.op().into(),
            target: c.target(),
            summary: summarize(base, c),
            ..Default::default()
        };
        for k in &sc.kinds {
            for e in g.of_kind(k) {
                if sc.property.as_ref().is_some_and(|p| !e.props.contains_key(p)) {
                    continue;
                }
                imp.entities += 1;
                if imp.sample.len() < 10 && can_read(e) {
                    imp.sample.push(e.id.clone());
                }
                scoped_entities.insert(e.id.as_str());
                if matches!(c, SchemaChange::DeleteObjectType { .. } | SchemaChange::RenameObjectType { .. }) {
                    for key in g.incident_keys(&e.id) {
                        imp.links += 1;
                        scoped_links.insert(key);
                    }
                }
            }
        }
        let touches_links = match c {
            SchemaChange::PutLinkType { name, def, .. } => {
                base.link_types.get(name).is_none_or(|old| link_data_changes(old, def))
            }
            _ => true,
        };
        for r in sc.rels.iter().filter(|_| touches_links) {
            for l in links_by_rel.get(r.as_str()).into_iter().flatten() {
                imp.links += 1;
                if imp.sample.len() < 10 && readable_id(&l.from) && readable_id(&l.to) {
                    imp.sample.push(format!("{} -{}-> {}", l.from, l.rel, l.to));
                }
                scoped_links.insert(link_key(l));
            }
        }
        impacts.push(imp);
    }

    // Find what breaks.
    let all_kinds: BTreeSet<&String> = scopes.iter().flat_map(|s| s.kinds.iter()).collect();
    let mut per_kind: BTreeMap<(String, Issue), Vec<&Entity>> = BTreeMap::new();
    for k in &all_kinds {
        for e in g.of_kind(k) {
            for issue in entity_issues(base, &new, e) {
                per_kind.entry((e.kind.clone(), issue)).or_default().push(e);
            }
        }
    }
    let mut link_issues: BTreeMap<(String, LinkIssue), Vec<&crate::model::Link>> = BTreeMap::new();
    for (rel, links) in &links_by_rel {
        let old_lt = base.link_type(rel);
        let new_lt = new.link_type(rel);
        let mut per_source: HashMap<&str, Vec<&crate::model::Link>> = HashMap::new();
        for l in links {
            let issue = match new_lt {
                None if old_lt.is_some() => Some(LinkIssue::RemovedRel),
                None => None,
                Some(_) => {
                    let (Some(f), Some(t)) = (g.get(&l.from), g.get(&l.to)) else { continue };
                    if new.validate_link(&f.kind, rel, &t.kind, strict).is_err() {
                        Some(LinkIssue::BadEndpoints)
                    } else {
                        per_source.entry(l.from.as_str()).or_default().push(l);
                        None
                    }
                }
            };
            if let Some(issue) = issue {
                link_issues.entry((rel.to_string(), issue)).or_default().push(l);
            }
        }
        let becomes_one = new_lt.is_some_and(|lt| lt.cardinality == Cardinality::One)
            && old_lt.is_none_or(|lt| lt.cardinality != Cardinality::One);
        if becomes_one {
            for (_, mut ls) in per_source {
                if ls.len() > 1 {
                    ls.sort_by_key(|l| std::cmp::Reverse(l.created_at));
                    link_issues
                        .entry((rel.to_string(), LinkIssue::Cardinality))
                        .or_default()
                        .extend(ls.into_iter().skip(1));
                }
            }
        }
    }

    let attribute = |kind: Option<&str>, property: Option<&str>, rel: Option<&str>| -> Option<usize> {
        scopes.iter().position(|s| {
            (kind.is_some_and(|k| s.kinds.contains(k))
                && (s.property.is_none() || property.is_none() || s.property.as_deref() == property))
                || rel.is_some_and(|r| s.rels.contains(r))
        })
    };
    // The change a value issue of `kind` goes with: the one that alters the
    // definition of `prop` for it. First a property change on a type of its
    // chain (before or after the change) or an interface above it, then a
    // put of one of those whose own definition of `prop` judges values
    // differently or that moves the kind, else the first change whose scope
    // holds it. A put that only edits a description is not what a value
    // issue is about.
    let value_change = |kind: &str, prop: &str| -> Option<usize> {
        let mut above: BTreeSet<&str> = BTreeSet::new();
        for s in [base, &new] {
            for t in s.type_chain(kind) {
                above.insert(t.name.as_str());
                above.extend(t.implements.iter().map(String::as_str));
            }
        }
        let differs = |a: Option<&PropertyDef>, b: Option<&PropertyDef>| a.map(value_rule) != b.map(value_rule);
        let changes = &set.changes;
        changes
            .iter()
            .position(|c| match c {
                SchemaChange::PutProperty { object_type, name, def, .. } => {
                    above.contains(object_type.as_str())
                        && name == prop
                        && differs(base.object_types.get(object_type).and_then(|t| t.properties.get(name)), Some(def))
                }
                SchemaChange::DeleteProperty { object_type, name, .. } => {
                    above.contains(object_type.as_str()) && name == prop
                }
                SchemaChange::RenameProperty { object_type, from, to } => {
                    above.contains(object_type.as_str()) && (from == prop || to == prop)
                }
                _ => false,
            })
            .or_else(|| {
                changes.iter().position(|c| match c {
                    SchemaChange::PutObjectType { name, def, .. } if above.contains(name.as_str()) => {
                        base.object_types.get(name).is_none_or(|old| {
                            old.extends != def.extends
                                || old.implements != def.implements
                                || differs(old.properties.get(prop), def.properties.get(prop))
                        })
                    }
                    SchemaChange::PutInterface { name, def } if above.contains(name.as_str()) => base
                        .interfaces
                        .get(name)
                        .is_none_or(|old| differs(old.properties.get(prop), def.properties.get(prop))),
                    _ => false,
                })
            })
            .or_else(|| attribute(Some(kind), Some(prop), None))
    };
    // A bare acknowledge; one with a check accepts only that check's issues.
    let acknowledged = |change: Option<usize>| -> bool {
        migs.iter().any(|mg| {
            matches!(mg.m, Migration::Acknowledge { check: None, .. }) && (mg.change.is_none() || mg.change == change)
        })
    };

    // Renames migrate their own data; the old names are not orphaned.
    let renamed_kinds: HashSet<&str> = set
        .changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::RenameObjectType { from, .. } => Some(from.as_str()),
            _ => None,
        })
        .collect();
    let renamed_rels: HashSet<&str> = set
        .changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::RenameLinkType { from, .. } => Some(from.as_str()),
            _ => None,
        })
        .collect();
    let renamed_props: Vec<(&str, &str)> = set
        .changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::RenameProperty { object_type, from, .. } => Some((object_type.as_str(), from.as_str())),
            _ => None,
        })
        .collect();
    let prop_renamed =
        |kind: &str, prop: &str| renamed_props.iter().any(|(t, f)| *f == prop && (kind == *t || base.kind_is(kind, t)));

    let mut fixes: BTreeMap<Id, Fix> = BTreeMap::new();
    let mut link_del: BTreeSet<LinkKey> = BTreeSet::new();
    let mut link_move: BTreeMap<LinkKey, String> = BTreeMap::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut needs: Vec<String> = Vec::new();
    let mut breaking = false;

    // Entity issues, grouped by (kind, issue).
    for ((kind, issue), ents) in &per_kind {
        let n = ents.len();
        let renamed = match issue {
            Issue::UnknownKind => renamed_kinds.contains(kind.as_str()),
            Issue::RemovedProperty(p) => prop_renamed(kind, p),
            _ => false,
        };
        if renamed {
            continue;
        }
        match issue {
            Issue::UnknownKind => {
                let at = attribute(Some(kind), None, None);
                breaking = true;
                let reason = format!("{n} {kind} entities have a kind the new schema no longer defines");
                add_reason(&mut impacts, at, reason.clone());
                let resolver = migs.iter().find(|mg| match &mg.m {
                    Migration::DeleteEntities { kind: k } | Migration::Retype { kind: k, .. } => {
                        k.as_deref() == Some(kind.as_str())
                    }
                    _ => false,
                });
                match resolver.map(|mg| &mg.m) {
                    Some(Migration::DeleteEntities { .. }) => {
                        for e in ents {
                            fixes.entry(e.id.clone()).or_default().delete = true;
                        }
                    }
                    Some(Migration::Retype { to, .. }) => {
                        for e in ents {
                            fixes.entry(e.id.clone()).or_default().retype = Some(to.clone());
                        }
                    }
                    _ if !strict && acknowledged(at) => {
                        warnings.push(format!("{n} {kind} entities stay as untyped data (acknowledged)"));
                    }
                    _ => needs.push(format!("{reason}: add delete_entities or retype")),
                }
            }
            Issue::BadState(state) => {
                let at = attribute(Some(kind), None, None);
                breaking = true;
                let reason = format!("{n} {kind} entities are in state '{state}', which the new schema does not allow");
                add_reason(&mut impacts, at, reason.clone());
                let target = migs.iter().find_map(|mg| match &mg.m {
                    Migration::MapStates { kind: k, map, default } if kind_matches(base, &new, kind, k.as_deref()) => {
                        map.get(state).or(default.as_ref()).cloned()
                    }
                    _ => None,
                });
                let removed = migs.iter().any(|mg| match &mg.m {
                    Migration::DeleteEntities { kind: k } | Migration::Retype { kind: k, .. } => {
                        k.as_deref() == Some(kind.as_str())
                    }
                    _ => false,
                });
                match target {
                    Some(t) => {
                        for e in ents {
                            fixes.entry(e.id.clone()).or_default().state = Some(t.clone());
                        }
                    }
                    None if removed => {}
                    None => needs.push(format!("{reason}: add map_states")),
                }
            }
            Issue::BadValue(prop) | Issue::RemovedProperty(prop) | Issue::LegacyValue(prop) => {
                let removed_prop = matches!(issue, Issue::RemovedProperty(_));
                // The change does not break values stored before an unchanged
                // typed rule: they are a warning, which a migration may still
                // resolve.
                let legacy = matches!(issue, Issue::LegacyValue(_));
                let at = value_change(kind, prop);
                let reason = if removed_prop {
                    format!("{n} {kind} entities hold values of {prop}, which the new schema no longer defines")
                } else {
                    let expected = new.prop_def(kind, prop).map(PropertyDef::expected).unwrap_or_default();
                    format!("{n} {kind} entities hold values of {prop} that are not {expected}")
                };
                if !legacy {
                    breaking = true;
                    add_reason(&mut impacts, at, reason.clone());
                }
                let resolver = migs.iter().find(|mg| match &mg.m {
                    Migration::SetDefault { kind: k, property: p, .. }
                    | Migration::Convert { kind: k, property: p }
                    | Migration::DropValues { kind: k, property: p } => {
                        p.as_deref() == Some(prop.as_str()) && kind_matches(base, &new, kind, k.as_deref())
                    }
                    _ => false,
                });
                let gone = migs.iter().any(|mg| match &mg.m {
                    Migration::DeleteEntities { kind: k } | Migration::Retype { kind: k, .. } => {
                        k.as_deref() == Some(kind.as_str())
                    }
                    _ => false,
                });
                match resolver.map(|mg| &mg.m) {
                    Some(Migration::SetDefault { value, .. }) => {
                        push_error(&mut plan.errors, default_misfit(&new, kind, prop, value));
                        for e in ents {
                            fixes.entry(e.id.clone()).or_default().set.insert(prop.clone(), value.clone());
                        }
                    }
                    Some(Migration::Convert { .. }) => {
                        let def = new.prop_def(kind, prop).cloned();
                        let mut dropped = 0;
                        for e in ents {
                            let converted = match (&def, e.props.get(prop)) {
                                (Some(d), Some(v)) => convert(d, v),
                                _ => None,
                            };
                            if converted.is_none() {
                                dropped += 1;
                            }
                            fixes
                                .entry(e.id.clone())
                                .or_default()
                                .set
                                .insert(prop.clone(), converted.unwrap_or(Value::Null));
                        }
                        if dropped > 0 {
                            warnings.push(format!(
                                "convert {kind}.{prop}: {dropped} values could not be converted and are dropped"
                            ));
                        }
                    }
                    Some(Migration::DropValues { .. }) => {
                        for e in ents {
                            fixes.entry(e.id.clone()).or_default().set.insert(prop.clone(), Value::Null);
                        }
                    }
                    _ if gone => {}
                    _ if legacy => warnings.push(format!(
                        "{reason}; they were stored before that rule (set_default, convert or drop_values would fix \
                         them)"
                    )),
                    _ if removed_prop && !strict && acknowledged(at) => {
                        warnings.push(format!("{n} {kind} entities keep untyped values of {prop} (acknowledged)"));
                    }
                    _ if removed_prop => needs.push(format!("{reason}: add drop_values or acknowledge")),
                    _ => needs.push(format!("{reason}: add set_default, convert or drop_values")),
                }
            }
            Issue::MissingRequired(prop) => {
                let fill = migs.iter().find_map(|mg| match &mg.m {
                    Migration::SetDefault { kind: k, property: p, value }
                        if p.as_deref() == Some(prop.as_str()) && kind_matches(base, &new, kind, k.as_deref()) =>
                    {
                        Some(value.clone())
                    }
                    _ => None,
                });
                match fill {
                    Some(v) => {
                        push_error(&mut plan.errors, default_misfit(&new, kind, prop, &v));
                        for e in ents {
                            fixes.entry(e.id.clone()).or_default().set.insert(prop.clone(), v.clone());
                        }
                    }
                    None => warnings.push(format!(
                        "{n} existing {kind} entities lack the newly required {prop} (add set_default to fill it)"
                    )),
                }
            }
        }
    }

    // Link issues.
    for ((rel, issue), links) in &link_issues {
        if *issue == LinkIssue::RemovedRel && renamed_rels.contains(rel.as_str()) {
            continue;
        }
        let n = links.len();
        let at = attribute(None, None, Some(rel));
        breaking = true;
        let reason = match issue {
            LinkIssue::RemovedRel => format!("{n} links use {rel}, which the new schema no longer defines"),
            LinkIssue::BadEndpoints => format!("{n} {rel} links connect kinds the new definition does not allow"),
            LinkIssue::Cardinality => format!("{n} {rel} links exceed the new single-valued cardinality"),
        };
        add_reason(&mut impacts, at, reason.clone());
        let resolver = migs.iter().find(|mg| match (&mg.m, issue) {
            (Migration::DeleteLinks { rel: r }, _) => r.as_deref() == Some(rel.as_str()),
            (Migration::MoveLinks { rel: r, .. }, LinkIssue::RemovedRel) => r.as_deref() == Some(rel.as_str()),
            (Migration::KeepLatest { rel: r }, LinkIssue::Cardinality) => r.as_deref() == Some(rel.as_str()),
            _ => false,
        });
        match resolver.map(|mg| &mg.m) {
            Some(Migration::DeleteLinks { .. }) | Some(Migration::KeepLatest { .. }) => {
                link_del.extend(links.iter().map(|l| link_key(l)));
            }
            Some(Migration::MoveLinks { to, .. }) => {
                for l in links {
                    link_move.insert(link_key(l), to.clone());
                }
            }
            _ if *issue == LinkIssue::RemovedRel && !strict && acknowledged(at) => {
                warnings.push(format!("{n} {rel} links stay as untyped relations (acknowledged)"));
            }
            _ => needs.push(format!(
                "{reason}: add {}",
                match issue {
                    LinkIssue::RemovedRel => "delete_links or move_links",
                    LinkIssue::BadEndpoints => "delete_links",
                    LinkIssue::Cardinality => "keep_latest or delete_links",
                }
            )),
        }
    }

    // Vocabulary breaks and the data moves implied by renames.
    for (i, c) in set.changes.iter().enumerate() {
        match c {
            SchemaChange::PutLinkType { name, def, .. } => {
                if let Some(old) = base.link_type(name) {
                    let in_use = links_by_rel.get(name.as_str()).is_some_and(|v| !v.is_empty());
                    if let Some(inv) = &old.inverse
                        && def.inverse.as_ref() != Some(inv)
                    {
                        breaking = true;
                        let reason = format!("the inverse name {inv} of {name} no longer resolves");
                        add_reason(&mut impacts, Some(i), reason.clone());
                        if !acknowledged(Some(i)) {
                            needs.push(format!("{reason}: add acknowledge"));
                        }
                    }
                    if old.symmetric != def.symmetric && in_use {
                        breaking = true;
                        let reason = format!("{name} changes symmetry while links use it");
                        add_reason(&mut impacts, Some(i), reason.clone());
                        if !acknowledged(Some(i)) {
                            needs.push(format!("{reason}: add acknowledge"));
                        }
                    }
                }
            }
            SchemaChange::DeleteInterface { name } => {
                warnings.push(format!("queries for kind {name} stop matching its former implementers"));
            }
            SchemaChange::DeleteActionType { name } => {
                warnings.push(format!("callers of action {name} will get not_found; existing receipts stay undoable"));
            }
            SchemaChange::RenameObjectType { from, to } => {
                let ents: Vec<&Entity> = g.of_kind(from).collect();
                if !ents.is_empty() {
                    breaking = true;
                    add_reason(
                        &mut impacts,
                        Some(i),
                        format!("ids of {} entities change from {from}:… to {to}:… (old ids redirect)", ents.len()),
                    );
                    for e in ents {
                        fixes.entry(e.id.clone()).or_default().retype = Some(to.clone());
                    }
                }
            }
            SchemaChange::RenameProperty { object_type, from, to } => {
                let kinds = &scopes[i].kinds;
                let mut n = 0;
                for k in kinds {
                    for e in g.of_kind(k) {
                        if let Some(v) = e.props.get(from) {
                            let f = fixes.entry(e.id.clone()).or_default();
                            f.set.insert(from.clone(), Value::Null);
                            f.set.insert(to.clone(), v.clone());
                            f.moved.insert(to.clone(), from.clone());
                            n += 1;
                        }
                    }
                }
                if n > 0 {
                    breaking = true;
                    add_reason(
                        &mut impacts,
                        Some(i),
                        format!(
                            "{n} entities move their {object_type}.{from} values to {to}; callers must use the new name"
                        ),
                    );
                }
                // Rules whose subject the rename could not tie to the renamed
                // type keep reading the old name (another type declares it).
                let old_pred = format!("prop.{from}");
                for r in new
                    .rules
                    .iter()
                    .filter(|r| r.when.iter().any(|a| a.get(1).and_then(Value::as_str) == Some(&old_pred)))
                {
                    warnings.push(format!(
                        "rule {} still reads {old_pred}, which {object_type} entities no longer carry; edit it if it meant {object_type}.{from}",
                        r.name
                    ));
                }
            }
            SchemaChange::RenameLinkType { from, to } => {
                let links = links_by_rel.get(from.as_str()).cloned().unwrap_or_default();
                if !links.is_empty() {
                    breaking = true;
                    add_reason(
                        &mut impacts,
                        Some(i),
                        format!("{} links move from {from} to {to}; callers must use the new name", links.len()),
                    );
                    for l in links {
                        link_move.insert(link_key(l), to.clone());
                    }
                }
            }
            _ => {}
        }
    }

    // Stored values that a retype or a rename moves under a definition that
    // refuses them. The stage replays the move without the typed rules (D6),
    // so the plan is where they are judged: they resolve like values that no
    // longer fit; unresolved, a move that breaks the value needs a migration,
    // and a value stored before its rule moves on with a warning.
    // (Migrations used there and by the typed detectors below.)
    let mut moved_used: HashSet<usize> = HashSet::new();
    let misfits = moved_misfits(base, &new, g, &fixes);
    for ((from, kind, prop), moves) in misfits {
        let def = new.prop_def(&kind, &prop);
        let expected = def.map(PropertyDef::expected).unwrap_or_default();
        let resolver = migs.iter().position(|mg| match &mg.m {
            Migration::SetDefault { kind: k, property: p, .. }
            | Migration::Convert { kind: k, property: p }
            | Migration::DropValues { kind: k, property: p } => {
                p.as_deref() == Some(prop.as_str())
                    && (kind_matches(base, &new, &kind, k.as_deref()) || kind_matches(base, &new, &from, k.as_deref()))
            }
            _ => false,
        });
        if let Some(i) = resolver {
            moved_used.insert(i);
            let m = &migs[i].m;
            if let Migration::SetDefault { value, .. } = m {
                push_error(&mut plan.errors, default_misfit(&new, &kind, &prop, value));
            }
            let mut dropped = 0;
            for (e, v, _) in &moves {
                let fixed = match m {
                    Migration::SetDefault { value, .. } => Some(value.clone()),
                    Migration::Convert { .. } => def.and_then(|d| convert(d, v)),
                    _ => Some(Value::Null),
                };
                dropped += usize::from(fixed.is_none());
                fixes.entry(e.id.clone()).or_default().set.insert(prop.clone(), fixed.unwrap_or(Value::Null));
            }
            if dropped > 0 {
                warnings
                    .push(format!("convert {kind}.{prop}: {dropped} values could not be converted and are dropped"));
            }
            continue;
        }
        let legacy = moves.iter().filter(|(_, _, stored_before)| *stored_before).count();
        let broken = moves.len() - legacy;
        if broken > 0 {
            breaking = true;
            let reason = format!("{broken} {from} entities move values into {kind}.{prop} that are not {expected}");
            let at = attribute(Some(&kind), Some(&prop), None).or_else(|| attribute(Some(&from), None, None));
            add_reason(&mut impacts, at, reason.clone());
            needs.push(format!("{reason}: add set_default, convert or drop_values"));
        }
        if legacy > 0 {
            warnings.push(format!(
                "{legacy} {from} entities move values into {kind}.{prop} that are not {expected}; they were stored \
                 before that rule and move unjudged (set_default, convert or drop_values would fix them)"
            ));
        }
    }

    // The typed ontology's enforced declarations (docs/design/TYPED.md
    // section 7.1): stored data that a rule breaks where the set changes the
    // effective rule (after inheritance and interfaces, renames aside), over
    // the data as the migration planned so far leaves it; then what the set
    // removes or loosens.
    let old = renamed_base(base, set);
    let ev = Evolution::new(&old, &new, g, set, &scopes, &migs, can_read);
    let mut samples: Vec<IssueSample> = Vec::new();
    let mut private: Vec<(String, String)> = Vec::new();
    let mut r = Resolution {
        impacts: &mut impacts,
        fixes: &mut fixes,
        link_del: &mut link_del,
        warnings: &mut warnings,
        needs: &mut needs,
        used: &mut moved_used,
        samples: &mut samples,
        breaking: &mut breaking,
        private: &mut private,
    };
    r.pass(&link_move, &migs, base, &new, |view| {
        let mut issues = ev.closed_issues(view);
        issues.extend(ev.link_property_issues(view));
        issues
    });
    // Card maximums after the links the passes before delete, and minimums
    // after both: every link the migration deletes counts for them, under a
    // rule that changes and under one that does not.
    r.pass(&link_move, &migs, base, &new, |view| ev.card_issues(view, true));
    r.pass(&link_move, &migs, base, &new, |view| ev.card_issues(view, false));
    // Unique tuples last: they compare the values the passes before leave.
    r.pass(&link_move, &migs, base, &new, |view| ev.unique_issues(view));
    let (loosened, dropped_tuples) = ev.loosening();
    for (at, reason) in loosened {
        if let Some(imp) = impacts.get_mut(at)
            && !imp.reasons.contains(&reason)
        {
            imp.reasons.push(reason);
        }
    }
    warnings.extend(dropped_tuples);

    // Build the migration.
    let mut mutations: Vec<Mutation> = Vec::new();
    let mut redirects: Vec<(Id, Id)> = Vec::new();
    let mut summary = MigrationSummary::default();
    let mut id_map: HashMap<&str, String> = HashMap::new();
    for (id, f) in &fixes {
        if let (Some(to), false) = (&f.retype, f.delete) {
            let key = id.split_once(':').map(|(_, k)| k).unwrap_or(id);
            let new_id = format!("{to}:{key}");
            if g.contains(&new_id) && !fixes.get(&new_id).is_some_and(|x| x.delete || x.retype.is_some()) {
                // Both ids are named only to a planner who may read both (D10).
                let taken = format!("{RETYPE_TAKEN}{id}: {new_id} already exists");
                plan.errors.push(if readable_id(id) && readable_id(&new_id) {
                    taken
                } else {
                    unreadable_error(&taken)
                });
            }
            id_map.insert(id.as_str(), new_id);
        }
    }
    let mapped = |id: &str| -> String { id_map.get(id).cloned().unwrap_or_else(|| id.to_string()) };
    // 1. Retyped entities are re-created under their new ids, then their
    // links (after every new id exists: retyped entities may link each other).
    let mut relinked: BTreeSet<LinkKey> = BTreeSet::new();
    let mut relinks: Vec<Mutation> = Vec::new();
    for (id, f) in &fixes {
        let Some(new_id) = id_map.get(id.as_str()) else { continue };
        let Some(e) = g.get(id) else { continue };
        let mut props = e.props.clone();
        for (k, v) in &f.set {
            if v.is_null() {
                props.remove(k);
            } else {
                props.insert(k.clone(), v.clone());
            }
        }
        mutations.push(Mutation::Upsert(EntityInput {
            id: Some(new_id.clone()),
            kind: f.retype.clone().unwrap_or_default(),
            workspace: Some(e.workspace.clone()),
            title: Some(e.title.clone()),
            state: f.state.clone().or_else(|| e.state.clone()),
            props,
            aliases: e.aliases.clone(),
            provenance: e.provenance.clone(),
            ..Default::default()
        }));
        redirects.push((id.clone(), new_id.clone()));
        summary.entities_retyped += 1;
        for key in g.incident_keys(id) {
            if !relinked.insert(key.clone()) || link_del.contains(&key) {
                continue;
            }
            let (from, rel, to) = &key;
            if fixes.get(from).is_some_and(|x| x.delete) || fixes.get(to).is_some_and(|x| x.delete) {
                continue;
            }
            let rel = link_move.get(&key).cloned().unwrap_or_else(|| rel.clone());
            let props = g.get_link(&key.0, &key.1, &key.2).map(|l| l.props.clone()).unwrap_or_default();
            relinks.push(Mutation::Link(LinkInput { from: mapped(from), rel, to: mapped(to), props }));
        }
    }
    mutations.append(&mut relinks);
    // 2. Other fixes patch entities in place.
    for (id, f) in &fixes {
        if f.delete || id_map.contains_key(id.as_str()) {
            continue;
        }
        let Some(e) = g.get(id) else { continue };
        if f.state.is_none() && f.set.is_empty() {
            continue;
        }
        mutations.push(Mutation::Upsert(EntityInput {
            id: Some(id.clone()),
            kind: e.kind.clone(),
            state: f.state.clone(),
            props: f.set.clone(),
            ..Default::default()
        }));
        summary.entities_updated += 1;
    }
    // 3. Link deletions and moves between entities that stay.
    let staying = |k: &LinkKey| {
        !relinked.contains(k)
            && !fixes.get(&k.0).is_some_and(|x| x.delete || x.retype.is_some())
            && !fixes.get(&k.2).is_some_and(|x| x.delete || x.retype.is_some())
    };
    for key in &link_del {
        summary.links_deleted += 1;
        if staying(key) {
            mutations.push(Mutation::Unlink(LinkInput::new(key.0.clone(), key.1.clone(), key.2.clone())));
        }
    }
    for (key, to_rel) in &link_move {
        summary.links_moved += 1;
        if link_del.contains(key) || !staying(key) {
            continue;
        }
        let props = g.get_link(&key.0, &key.1, &key.2).map(|l| l.props.clone()).unwrap_or_default();
        mutations.push(Mutation::Unlink(LinkInput::new(key.0.clone(), key.1.clone(), key.2.clone())));
        mutations.push(Mutation::Link(LinkInput {
            from: key.0.clone(),
            rel: to_rel.clone(),
            to: key.2.clone(),
            props,
        }));
    }
    // 4. Deletions (removed kinds and the old ids of retyped entities).
    for (id, f) in &fixes {
        if f.delete {
            summary.entities_deleted += 1;
            mutations.push(Mutation::Delete(EntityRef { id: id.clone() }));
        } else if id_map.contains_key(id.as_str()) {
            mutations.push(Mutation::Delete(EntityRef { id: id.clone() }));
        }
    }
    summary.mutations = mutations.len();

    // Unused migrations are worth a warning: they usually mean a typo.
    for (idx, mg) in migs.iter().enumerate() {
        let used = match &mg.m {
            Migration::Acknowledge { .. } => true,
            Migration::DeleteEntities { kind } | Migration::Retype { kind, .. } => {
                kind.as_ref().is_some_and(|k| per_kind.keys().any(|(kk, i)| kk == k && *i == Issue::UnknownKind))
            }
            Migration::MapStates { kind, .. } => per_kind
                .keys()
                .any(|(kk, i)| matches!(i, Issue::BadState(_)) && kind_matches(base, &new, kk, kind.as_deref())),
            Migration::SetDefault { kind, property, .. }
            | Migration::Convert { kind, property }
            | Migration::DropValues { kind, property } => per_kind.keys().any(|(kk, i)| match i {
                Issue::BadValue(p) | Issue::LegacyValue(p) | Issue::RemovedProperty(p) | Issue::MissingRequired(p) => {
                    property.as_deref() == Some(p.as_str()) && kind_matches(base, &new, kk, kind.as_deref())
                }
                _ => false,
            }),
            Migration::DeleteLinks { rel } | Migration::MoveLinks { rel, .. } | Migration::KeepLatest { rel } => {
                rel.as_ref().is_some_and(|r| link_issues.keys().any(|(rr, _)| rr == r))
            }
        };
        if !used && !moved_used.contains(&idx) {
            warnings.push(format!(
                "migration {} matches no affected data",
                serde_json::to_string(&mg.m).unwrap_or_default()
            ));
        }
    }

    // Deletes that look like renames.
    let renames = likely_renames(base, &new, set);
    for r in &renames {
        warnings.push(rename_warning(base, g, r));
    }

    let reindex: Vec<String> = all_kinds.iter().map(|k| k.to_string()).collect();
    plan.likely_renames = renames;
    plan.entities_affected = scoped_entities.len();
    plan.links_affected = scoped_links.len();
    plan.changes = impacts;
    plan.breaking = breaking;
    plan.needs_migration = needs;
    plan.warnings = warnings;
    plan.migration = summary;
    plan.issue_samples = samples;
    plan.private_texts = private;
    plan.valid = plan.errors.is_empty();
    Planned { plan, schema: Some(new), mutations, redirects, reindex }
}

/// Add `reason` to the change at `at` (none: the whole set), which makes
/// that change breaking.
fn add_reason(impacts: &mut [ChangeImpact], at: Option<usize>, reason: String) {
    if let Some(imp) = at.and_then(|i| impacts.get_mut(i)) {
        imp.breaking = true;
        if !imp.reasons.contains(&reason) {
            imp.reasons.push(reason);
        }
    }
}

// ── typed declarations: detectors and loosening (TYPED.md section 7.1) ───

/// `base` with the set's renames applied, so its rules carry the names of
/// the new schema and a rename alone changes no effective rule. A rename of
/// something the set itself creates fails here and is skipped: what it
/// renames had no rules before.
fn renamed_base<'s>(base: &'s Schema, set: &SchemaChangeSet) -> Cow<'s, Schema> {
    let renames = set.changes.iter().filter(|c| {
        matches!(
            c,
            SchemaChange::RenameObjectType { .. }
                | SchemaChange::RenameProperty { .. }
                | SchemaChange::RenameLinkType { .. }
        )
    });
    let mut out: Option<Schema> = None;
    for c in renames {
        let s = out.get_or_insert_with(|| base.clone());
        // A rename the base cannot take names something the set creates.
        let _ = apply_one(s, c);
    }
    out.map_or(Cow::Borrowed(base), Cow::Owned)
}

/// A link's key, borrowed: `(from, rel, to)`.
type LinkRef<'a> = (&'a str, &'a str, &'a str);

/// The borrowed key of `l`.
fn link_ref(l: &crate::model::Link) -> LinkRef<'_> {
    (&l.from, &l.rel, &l.to)
}

/// The stored graph as the migration planned so far leaves it: deleted and
/// retyped objects, values set or dropped, links deleted or moved.
struct Projection<'p> {
    fixes: &'p BTreeMap<Id, Fix>,
    /// Links the migration deletes, by borrowed key (a link is looked up
    /// without copying its key).
    del: HashSet<LinkRef<'p>>,
    /// Links the migration moves, with their relation after it.
    moves: HashMap<LinkRef<'p>, &'p str>,
}

impl<'p> Projection<'p> {
    fn new(
        fixes: &'p BTreeMap<Id, Fix>,
        link_del: &'p BTreeSet<LinkKey>,
        link_move: &'p BTreeMap<LinkKey, String>,
    ) -> Self {
        let key = |k: &'p LinkKey| (k.0.as_str(), k.1.as_str(), k.2.as_str());
        Self {
            fixes,
            del: link_del.iter().map(key).collect(),
            moves: link_move.iter().map(|(k, to)| (key(k), to.as_str())).collect(),
        }
    }

    /// `e`'s kind after the migration, or `None` when it deletes `e`.
    fn kind<'s>(&'s self, e: &'s Entity) -> Option<&'s str> {
        match self.fixes.get(&e.id) {
            Some(f) if f.delete => None,
            Some(f) => Some(f.retype.as_deref().unwrap_or(&e.kind)),
            None => Some(&e.kind),
        }
    }

    /// The kinds of `es` after the migration, each once, in the order its
    /// first object comes (objects the migration deletes have none).
    fn distinct_kinds<'s>(&'s self, es: &[&'s Entity]) -> Vec<&'s str> {
        let mut seen: HashSet<&str> = HashSet::new();
        es.iter().filter_map(|e| self.kind(e)).filter(|k| seen.insert(*k)).collect()
    }

    /// `e`'s value of `prop` after the migration, when it is not `null`.
    fn value<'s>(&'s self, e: &'s Entity, prop: &str) -> Option<&'s Value> {
        let v = match self.fixes.get(&e.id).and_then(|f| f.set.get(prop)) {
            Some(v) => v,
            None => e.props.get(prop)?,
        };
        (!v.is_null()).then_some(v)
    }

    /// The properties `e` holds a value of after the migration.
    fn props<'s>(&'s self, e: &'s Entity) -> Vec<&'s str> {
        let set = self.fixes.get(&e.id).map(|f| &f.set);
        let kept = e.props.iter().filter(|(k, _)| set.is_none_or(|s| !s.contains_key(*k)));
        kept.chain(set.into_iter().flatten()).filter(|(_, v)| !v.is_null()).map(|(k, _)| k.as_str()).collect()
    }

    /// `l`'s relation after the migration, or `None` when it goes.
    fn rel<'s>(&'s self, l: &'s crate::model::Link) -> Option<&'s str> {
        let gone = |id: &str| self.fixes.get(id).is_some_and(|f| f.delete);
        if gone(&l.from) || gone(&l.to) {
            return None;
        }
        if self.del.is_empty() && self.moves.is_empty() {
            return Some(&l.rel);
        }
        let key: LinkRef<'_> = (&l.from, &l.rel, &l.to);
        if self.del.contains(&key) {
            return None;
        }
        Some(self.moves.get(&key).copied().unwrap_or(l.rel.as_str()))
    }
}

/// Does `m` delete, move or re-create stored links (what can push an object
/// past a link-count bound)?
fn moves_links(m: &Migration) -> bool {
    matches!(
        m,
        Migration::DeleteLinks { .. }
            | Migration::MoveLinks { .. }
            | Migration::KeepLatest { .. }
            | Migration::DeleteEntities { .. }
            | Migration::Retype { .. }
    )
}

/// Does `m` write new values (what can make objects share a unique tuple)?
fn writes_values(m: &Migration) -> bool {
    matches!(m, Migration::SetDefault { .. } | Migration::Convert { .. })
}

/// What resolves a [`TypedIssue`] besides an acknowledgement of its check.
enum Remedy<'g> {
    /// `drop_values` of each property drops it from its objects. A
    /// `drop_values` selects an object by its kind after the migration
    /// (`kind`) or by its stored kind, as for values a retype moves.
    DropValues { kind: String, props: Vec<(String, Vec<&'g Entity>)> },
    /// `delete_links` of `rel` (and `keep_latest`, when `keep_latest`)
    /// deletes `links`.
    DeleteLinks { rel: String, links: Vec<LinkKey>, keep_latest: bool },
    /// Nothing in the migration: the data is fixed first, or acknowledged.
    Nothing,
}

impl Remedy<'_> {
    /// The migrations of `migs` that carry out this remedy, when they cover
    /// all of it.
    fn migrations(&self, migs: &[Mig], base: &Schema, new: &Schema) -> Option<Vec<usize>> {
        match self {
            Remedy::DropValues { kind, props } => {
                let mut used = Vec::new();
                for (prop, ents) in props {
                    let drops = |mg: &Mig, kind: &str| {
                        matches!(&mg.m, Migration::DropValues { kind: k, property: Some(p) }
                            if p == prop && kind_matches(base, new, kind, k.as_deref()))
                    };
                    if let Some(i) = migs.iter().position(|mg| drops(mg, kind)) {
                        used.push(i);
                        continue;
                    }
                    for e in ents {
                        used.push(migs.iter().position(|mg| drops(mg, &e.kind))?);
                    }
                }
                used.sort_unstable();
                used.dedup();
                Some(used)
            }
            Remedy::DeleteLinks { rel, keep_latest, .. } => migs
                .iter()
                .position(|mg| match &mg.m {
                    Migration::DeleteLinks { rel: r } => r.as_deref() == Some(rel.as_str()),
                    Migration::KeepLatest { rel: r } => *keep_latest && r.as_deref() == Some(rel.as_str()),
                    _ => false,
                })
                .map(|i| vec![i]),
            Remedy::Nothing => None,
        }
    }
}

/// Stored data that a new or newly inherited enforced declaration breaks.
struct TypedIssue<'g> {
    /// The check an `acknowledge` names to accept it.
    check: &'static str,
    /// The change that alters the rule (none: the whole set).
    change: Option<usize>,
    /// Why it breaks, with the count.
    reason: String,
    /// The warning when it is acknowledged, with the accepted count.
    kept: String,
    /// When `reason` and `kept` name what only the planner may read (an
    /// undeclared property is data, not vocabulary), how a stored plan says
    /// them instead: see [`Neutral`] and
    /// [`SchemaPlan::without_reader_facts`].
    neutral: Option<Neutral<'g>>,
    /// What `needs_migration` suggests.
    resolvers: &'static str,
    remedy: Remedy<'g>,
    sample: Vec<String>,
}

/// How a stored plan says the issues of one kind that name what only the
/// planner may read (D10): one text per kind and per list, counting the
/// objects of the kind's issues that end up there. The changes' reasons
/// count every holder; `needs_migration` the holders of the issues no
/// migration resolves; the warnings those an `acknowledge` keeps.
struct Neutral<'g> {
    /// The kind whose issues share the texts.
    kind: String,
    /// The objects this issue is about.
    holders: Vec<&'g str>,
    /// The reason and the acknowledged warning for a count of objects of
    /// the kind, naming nothing else.
    texts: fn(usize, &str) -> (String, String),
}

/// What became of one issue.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Outcome {
    /// A migration resolves it.
    Migrated,
    /// An `acknowledge` keeps the data, with a warning.
    Kept,
    /// It needs a migration.
    Needs,
}

/// The planner state a [`TypedIssue`] is resolved into.
struct Resolution<'r> {
    impacts: &'r mut Vec<ChangeImpact>,
    fixes: &'r mut BTreeMap<Id, Fix>,
    link_del: &'r mut BTreeSet<LinkKey>,
    warnings: &'r mut Vec<String>,
    needs: &'r mut Vec<String>,
    /// Indexes of the migrations that resolve something.
    used: &'r mut HashSet<usize>,
    samples: &'r mut Vec<IssueSample>,
    breaking: &'r mut bool,
    /// Texts that name what only the planner may read, each with the text
    /// a stored plan keeps instead ([`SchemaPlan::private_texts`]).
    private: &'r mut Vec<(String, String)>,
}

impl Resolution<'_> {
    /// Run `detect` over the data as the migration planned so far leaves
    /// it, then [resolve](Self::resolve) what it finds.
    fn pass<'g>(
        &mut self,
        link_move: &BTreeMap<LinkKey, String>,
        migs: &[Mig],
        base: &Schema,
        new: &Schema,
        detect: impl FnOnce(&Projection<'_>) -> Vec<TypedIssue<'g>>,
    ) {
        let issues = detect(&Projection::new(&*self.fixes, &*self.link_del, link_move));
        self.resolve(issues, migs, base, new);
    }

    /// Every issue breaks the plan and names its change. Matching
    /// `drop_values`, `delete_links` or `keep_latest` migrations join the
    /// migration; else an `acknowledge` with the issue's check (on its
    /// change or on the set) keeps the data with a warning; else it needs a
    /// migration.
    fn resolve(&mut self, issues: Vec<TypedIssue<'_>>, migs: &[Mig], base: &Schema, new: &Schema) {
        let mut private: Vec<Resolved<'_>> = Vec::new();
        for issue in issues {
            *self.breaking = true;
            add_reason(self.impacts.as_mut_slice(), issue.change, issue.reason.clone());
            let needs = format!("{}: {}", issue.reason, issue.resolvers);
            let outcome = match issue.remedy.migrations(migs, base, new) {
                Some(used) => {
                    self.used.extend(used);
                    match &issue.remedy {
                        Remedy::DropValues { props, .. } => {
                            for (prop, ents) in props {
                                for e in ents {
                                    self.fixes.entry(e.id.clone()).or_default().set.insert(prop.clone(), Value::Null);
                                }
                            }
                        }
                        Remedy::DeleteLinks { links, .. } => self.link_del.extend(links.iter().cloned()),
                        Remedy::Nothing => {}
                    }
                    Outcome::Migrated
                }
                None if acknowledges(migs, issue.change, issue.check) => {
                    self.warnings.push(issue.kept.clone());
                    Outcome::Kept
                }
                None => {
                    self.needs.push(needs.clone());
                    Outcome::Needs
                }
            };
            if let Some(neutral) = issue.neutral {
                private.push(Resolved {
                    neutral,
                    outcome,
                    reason: issue.reason.clone(),
                    needs,
                    kept: issue.kept,
                    resolvers: issue.resolvers,
                });
            }
            self.samples.push(IssueSample {
                check: issue.check.into(),
                change: issue.change,
                reason: issue.reason,
                sample: issue.sample,
            });
        }
        self.private.extend(neutral_texts(&private));
    }
}

/// One resolved issue whose texts name what only the planner may read.
struct Resolved<'g> {
    neutral: Neutral<'g>,
    outcome: Outcome,
    /// The issue's reason, as the change lists it.
    reason: String,
    /// Its `needs_migration` entry.
    needs: String,
    /// Its warning when acknowledged.
    kept: String,
    resolvers: &'static str,
}

/// The texts a stored plan keeps instead of the private ones of `issues`,
/// as [`SchemaPlan::private_texts`] pairs. Per kind, the reason counts every
/// holder of the kind's issues, the `needs_migration` entry the holders of
/// those no migration resolves, the warning those an `acknowledge` keeps.
/// An object holding several of the kind's properties counts once.
fn neutral_texts(issues: &[Resolved<'_>]) -> Vec<(String, String)> {
    // The holders per kind, of all its issues and of those with each
    // outcome: one pass, not one per issue.
    let mut holders: HashMap<(&str, Option<Outcome>), BTreeSet<&str>> = HashMap::new();
    for r in issues {
        let kind = r.neutral.kind.as_str();
        for key in [(kind, None), (kind, Some(r.outcome))] {
            holders.entry(key).or_default().extend(r.neutral.holders.iter().copied());
        }
    }
    let count = |kind: &str, only: Option<Outcome>| holders.get(&(kind, only)).map_or(0, BTreeSet::len);
    let mut out = Vec::new();
    for r in issues {
        let (kind, texts) = (r.neutral.kind.as_str(), r.neutral.texts);
        out.push((r.reason.clone(), texts(count(kind, None), kind).0));
        match r.outcome {
            Outcome::Needs => {
                let stored = texts(count(kind, Some(Outcome::Needs)), kind).0;
                out.push((r.needs.clone(), format!("{stored}: {}", r.resolvers)));
            }
            Outcome::Kept => out.push((r.kept.clone(), texts(count(kind, Some(Outcome::Kept)), kind).1)),
            Outcome::Migrated => {}
        }
    }
    out
}

/// The reason and the acknowledged warning of `n` objects of closed `kind`
/// that hold properties it does not declare, naming none of them.
fn unnamed_undeclared(n: usize, kind: &str) -> (String, String) {
    (
        format!("{n} {kind} entities hold properties that closed {kind} does not declare"),
        format!(
            "{n} {kind} entities keep properties that closed {kind} does not declare (acknowledged undeclared_property)"
        ),
    )
}

/// Does the set acknowledge the issues of `check` attributed to `change`
/// (an `acknowledge { check }` on that change, or on the whole set)?
fn acknowledges(migs: &[Mig], change: Option<usize>, check: &str) -> bool {
    migs.iter().any(|mg| {
        matches!(&mg.m, Migration::Acknowledge { check: Some(c), .. } if c == check)
            && (mg.change.is_none() || mg.change == change)
    })
}

/// A property definition without the fields that do not judge values.
fn value_rule(d: &PropertyDef) -> PropertyDef {
    PropertyDef { description: String::new(), searchable: false, ..d.clone() }
}

/// Do two property maps judge values differently?
fn rules_differ(a: &BTreeMap<String, PropertyDef>, b: &BTreeMap<String, PropertyDef>) -> bool {
    a.len() != b.len() || a.iter().any(|(k, d)| b.get(k).is_none_or(|e| value_rule(d) != value_rule(e)))
}

/// The names among a link's properties `props` that link type `lt` refuses
/// (section 4.5, as [`LinkType::check_props`] judges them): a value that does
/// not fit its declaration, an undeclared name on a closed type, a required
/// property absent. Empty exactly when `check_props` accepts `props`.
fn link_prop_faults<'a>(lt: &'a LinkType, props: &'a Map<String, Value>) -> BTreeSet<&'a str> {
    let refused = props.iter().filter(|(name, value)| match lt.properties.get(*name) {
        None => lt.closed,
        Some(def) => !def.accepts(value),
    });
    let missing =
        lt.properties.iter().filter(|(name, def)| def.required && props.get(*name).is_none_or(Value::is_null));
    refused.map(|(name, _)| name.as_str()).chain(missing.map(|(name, _)| name.as_str())).collect()
}

/// Is a property of `kind` a timestamp in `schema` (unique tuples compare
/// timestamps as instants)?
fn is_timestamp(schema: &Schema, kind: &str, prop: &str) -> bool {
    schema.prop_def(kind, prop).is_some_and(|d| d.ty == PropType::Timestamp)
}

/// Is every member of `tuple` among `members` (as sets: order aside)?
/// Objects that share `members` then share `tuple` too.
fn tuple_within(tuple: &[String], members: &[String]) -> bool {
    !tuple.is_empty() && tuple.iter().all(|m| members.contains(m))
}

/// Does type `to` accept every value type `from` accepts, and more (a
/// typed rule loosened: `int` to `float`, `date` to a string type or
/// `timestamp`, `enum` to a string type, anything to `json`)? `string` and
/// `text` accept the same values.
fn widens(from: PropType, to: PropType) -> bool {
    use PropType::{Date, Enum, Float, Int, Json, String, Text, Timestamp};
    from != to
        && (to == Json
            || matches!((from, to), (Int, Float) | (Date, String | Text | Timestamp) | (Enum, String | Text)))
}

/// What `old` to `new` loosens on one property (`owner` names it): a range
/// bound dropped or widened, element types dropped or widened, `date`
/// widened to a type that accepts more.
fn property_loosening(old: &PropertyDef, new: &PropertyDef, owner: &str) -> Vec<String> {
    let mut out = Vec::new();
    match (old.min, new.min) {
        (Some(a), None) => out.push(format!("drops min {a} of {owner}")),
        (Some(a), Some(b)) if b < a => out.push(format!("lowers min of {owner} from {a} to {b}")),
        _ => {}
    }
    match (old.max, new.max) {
        (Some(a), None) => out.push(format!("drops max {a} of {owner}")),
        (Some(a), Some(b)) if b > a => out.push(format!("raises max of {owner} from {a} to {b}")),
        _ => {}
    }
    match (old.items, new.items) {
        (Some(t), None) => out.push(format!("drops items ({}) of {owner}", t.name())),
        (Some(a), Some(b)) if widens(a, b) => {
            out.push(format!("widens items of {owner} from {} to {}", a.name(), b.name()))
        }
        _ => {}
    }
    if old.ty == PropType::Date && widens(old.ty, new.ty) {
        out.push(format!("widens {owner} from date to {}", new.ty.name()));
    }
    out
}

/// What `old` to `new` loosens on one link property beyond
/// [`property_loosening`] (`owner` names it): every rule of a link property
/// is enforced (D4), so a type widened, enum values added, a pattern dropped
/// or changed, or a `max_length` dropped or raised loosens it too.
fn link_property_loosening(old: &PropertyDef, new: &PropertyDef, owner: &str) -> Vec<String> {
    let mut out = Vec::new();
    // A widened `date` is named by property_loosening.
    if old.ty != PropType::Date && widens(old.ty, new.ty) {
        out.push(format!("widens {owner} from {} to {}", old.ty.name(), new.ty.name()));
    }
    if old.ty == PropType::Enum && new.ty == PropType::Enum {
        let added: Vec<&str> = new.values.iter().filter(|v| !old.values.contains(v)).map(String::as_str).collect();
        if !added.is_empty() {
            out.push(format!("adds values {} to {owner}", added.join("|")));
        }
    }
    match (&old.pattern, &new.pattern) {
        (Some(_), None) => out.push(format!("drops pattern of {owner}")),
        (Some(a), Some(b)) if a != b => out.push(format!("changes pattern of {owner}")),
        _ => {}
    }
    match (old.max_length, new.max_length) {
        (Some(a), None) => out.push(format!("drops max_length {a} of {owner}")),
        (Some(a), Some(b)) if b > a => out.push(format!("raises max_length of {owner} from {a} to {b}")),
        _ => {}
    }
    out
}

/// The declaration a kind's effective definition of `prop` comes from (as
/// [`Schema::prop_def`] resolves it): a type of its chain, else an
/// interface (`interface name`).
fn prop_owner(s: &Schema, kind: &str, prop: &str) -> Option<String> {
    let chain = s.type_chain(kind);
    chain.iter().find(|t| t.properties.contains_key(prop)).map(|t| t.name.clone()).or_else(|| {
        chain
            .iter()
            .flat_map(|t| t.implements.iter())
            .find(|i| s.interfaces.get(*i).is_some_and(|x| x.properties.contains_key(prop)))
            .map(|i| format!("interface {i}"))
    })
}

/// What one link-count bound loosens from `old` to `new`.
fn card_loosening(field: &str, rel: &str, old: Option<Card>, new: Option<Card>) -> Option<String> {
    let old = old?;
    let Some(new) = new else { return Some(format!("drops {field} {old} of {rel}")) };
    let looser = new.min < old.min || old.max.is_some_and(|m| new.max.is_none_or(|n| n > m));
    looser.then(|| format!("loosens {field} of {rel} from {old} to {new}"))
}

/// One link-count bound of the new schema, with the bound of the same field
/// in the old one when it counted the same end (a link type that turns
/// symmetric or stops being so counts other links under the same `card`:
/// that bound is new).
struct Bound<'a> {
    lt: &'a LinkType,
    old_lt: Option<&'a LinkType>,
    end: LinkEnd,
    field: &'static str,
    card: Card,
    old: Option<(LinkEnd, &'static str, Card)>,
    /// The relation the stored links of `lt` carry.
    stored_rel: &'a str,
}

/// The objects above one maximum of a link type (see
/// [`Evolution::card_issues`]), each with its links at the bound's end, and
/// the issue that reports them, whose remedy's links are chosen with the
/// other maximum of the type ([`extra_links`]).
struct Over<'g> {
    end: LinkEnd,
    max: usize,
    over: Vec<(&'g Entity, Vec<&'g crate::model::Link>)>,
    issue: TypedIssue<'g>,
}

/// The links `keep_latest` (or `delete_links`) deletes above the maximums
/// `overs` of one link type: newest first, a link stays while every object
/// above a maximum that it counts for keeps no more than that maximum, and
/// the rest go. With both `card` and `inverse_card` exceeded, deleting a
/// link counted at both of its ends can bring both under their bound, so
/// the bounds are resolved together rather than each deleting its own
/// oldest links.
fn extra_links(overs: &[Over<'_>]) -> Vec<LinkKey> {
    let mut links: Vec<&crate::model::Link> =
        overs.iter().flat_map(|o| o.over.iter().flat_map(|(_, ls)| ls.iter().copied())).collect();
    links.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| link_ref(a).cmp(&link_ref(b))));
    links.dedup_by(|a, b| link_ref(a) == link_ref(b));
    let held: Vec<HashSet<&str>> = overs.iter().map(|o| o.over.iter().map(|(e, _)| e.id.as_str()).collect()).collect();
    let mut kept: Vec<HashMap<&str, usize>> = vec![HashMap::new(); overs.len()];
    let mut extra = Vec::new();
    for l in links {
        let full = overs.iter().zip(&held).zip(&kept).any(|((o, held), kept)| {
            o.end.ends(&l.from, &l.to).any(|id| held.contains(id) && kept.get(id).copied().unwrap_or(0) >= o.max)
        });
        if full {
            extra.push(link_key(l));
            continue;
        }
        for ((o, held), kept) in overs.iter().zip(&held).zip(kept.iter_mut()) {
            for id in o.end.ends(&l.from, &l.to).filter(|id| held.contains(id)) {
                *kept.entry(id).or_default() += 1;
            }
        }
    }
    extra.sort();
    extra
}

/// The name the stored links of relation `rel` carry before the set's
/// `rename_link_type` changes (followed back through a chain of them).
fn rel_before_renames(set: &SchemaChangeSet, rel: &str) -> String {
    let mut cur = rel.to_string();
    for c in set.changes.iter().rev() {
        if let SchemaChange::RenameLinkType { from, to } = c
            && *to == cur
        {
            cur = from.clone();
        }
    }
    cur
}

/// The effective rule of a kind an issue is about: an issue goes with the
/// change that alters that rule ([`Evolution::kind_change`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum KindRule {
    /// `closed`, and the properties a closed kind declares.
    Closed,
    /// The `unique` tuples.
    Unique,
    /// Where the kind sits (`extends`, `implements`) alone: the kinds a
    /// link type's ends allow.
    Place,
    /// Any of those, or a property's definition.
    Any,
}

/// The typed ontology's evolution detectors over one plan: `old` is the base
/// schema with the set's renames ([`renamed_base`]), `new` the planned one.
struct Evolution<'a, 'g> {
    old: &'a Schema,
    new: &'a Schema,
    g: &'g Graph,
    set: &'a SchemaChangeSet,
    scopes: &'a [Scope],
    /// The set's migrations, normalized ([`normalize`]).
    migs: &'a [Mig],
    can_read: &'a dyn Fn(&Entity) -> bool,
    /// Stored kinds the set renames, with their names in the new schema.
    renamed: HashMap<String, String>,
    /// Relations the set renames to, with the name their stored links carry.
    stored_rels: HashMap<String, String>,
}

impl<'a, 'g> Evolution<'a, 'g> {
    fn new(
        old: &'a Schema,
        new: &'a Schema,
        g: &'g Graph,
        set: &'a SchemaChangeSet,
        scopes: &'a [Scope],
        migs: &'a [Mig],
        can_read: &'a dyn Fn(&Entity) -> bool,
    ) -> Self {
        let mut renamed: HashMap<String, String> = HashMap::new();
        let mut stored_rels: HashMap<String, String> = HashMap::new();
        for c in &set.changes {
            match c {
                SchemaChange::RenameObjectType { from, to } => {
                    let mut chained = false;
                    for cur in renamed.values_mut().filter(|cur| *cur == from) {
                        *cur = to.clone();
                        chained = true;
                    }
                    if !chained && !renamed.contains_key(from) {
                        renamed.insert(from.clone(), to.clone());
                    }
                }
                SchemaChange::RenameLinkType { to, .. } => {
                    stored_rels.insert(to.clone(), rel_before_renames(set, to));
                }
                _ => {}
            }
        }
        Self { old, new, g, set, scopes, migs, can_read, renamed, stored_rels }
    }

    /// The name stored kind `kind` has in `old`.
    fn old_kind<'k>(&'k self, kind: &'k str) -> &'k str {
        self.renamed.get(kind).map_or(kind, String::as_str)
    }

    /// The name stored links of the new relation `rel` carry.
    fn stored_rel<'k>(&'k self, rel: &'k str) -> &'k str {
        self.stored_rels.get(rel).map_or(rel, String::as_str)
    }

    /// The `put_object_type` of `kind` that changes what `alters` compares
    /// (old definition, new one) or declares the type anew, if the set has
    /// one.
    fn put_of(&self, kind: &str, alters: impl Fn(&ObjectType, &ObjectType) -> bool) -> Option<usize> {
        self.set.changes.iter().position(|c| match c {
            SchemaChange::PutObjectType { name, def, .. } if name == kind => {
                self.old.object_types.get(name).is_none_or(|old| alters(old, def))
            }
            _ => false,
        })
    }

    /// Does change `c` put a type or interface of `above` (a kind's chain
    /// and its interfaces) in a way that alters `rule` for the kind? A type
    /// or interface the set declares anew alters every rule; a type that
    /// moves (a new `extends` or `implements`) alters every rule of the
    /// kinds below it.
    fn alters(&self, c: &SchemaChange, above: &BTreeSet<&str>, rule: KindRule) -> bool {
        // A closed kind that declares fewer properties refuses more.
        let fewer =
            |a: &BTreeMap<String, PropertyDef>, b: &BTreeMap<String, PropertyDef>| a.keys().any(|k| !b.contains_key(k));
        match c {
            SchemaChange::PutObjectType { name, def, .. } if above.contains(name.as_str()) => {
                let Some(old) = self.old.object_types.get(name) else { return true };
                let moved = old.extends != def.extends || old.implements != def.implements;
                moved
                    || match rule {
                        KindRule::Closed => old.closed != def.closed || fewer(&old.properties, &def.properties),
                        KindRule::Unique => old.unique != def.unique,
                        KindRule::Place => false,
                        KindRule::Any => {
                            old.closed != def.closed
                                || old.unique != def.unique
                                || rules_differ(&old.properties, &def.properties)
                        }
                    }
            }
            SchemaChange::PutInterface { name, def } if above.contains(name.as_str()) => {
                let Some(old) = self.old.interfaces.get(name) else { return true };
                match rule {
                    KindRule::Closed => fewer(&old.properties, &def.properties),
                    KindRule::Any => rules_differ(&old.properties, &def.properties),
                    KindRule::Unique | KindRule::Place => false,
                }
            }
            _ => false,
        }
    }

    /// The first change carrying a migration that `wanted` accepts (what
    /// moves the stored data an issue is about), or none when only the set
    /// carries one.
    fn migration_change(&self, wanted: impl Fn(&Migration) -> bool) -> Option<usize> {
        self.set.changes.iter().position(|c| c.migrations().iter().any(&wanted))
    }

    /// The change whose migration moves the stored links of `rel` (links
    /// it deletes, keeps the latest of or moves out, under `rel` or the
    /// name `stored` they carry, or links it moves into `rel`), else the
    /// first change carrying a migration that deletes, moves or re-creates
    /// links. Where a rule stays as it was, that migration is what pushes
    /// an object past it, and what an acknowledgement goes with.
    fn link_migration_change(&self, rel: &str, stored: &str) -> Option<usize> {
        let names = |r: &Option<String>| r.as_deref().is_some_and(|r| r == rel || r == stored);
        self.migs
            .iter()
            .filter(|mg| mg.change.is_some())
            .find(|mg| match &mg.m {
                Migration::DeleteLinks { rel: r } | Migration::KeepLatest { rel: r } => names(r),
                Migration::MoveLinks { rel: r, to } => names(r) || to == rel,
                _ => false,
            })
            .and_then(|mg| mg.change)
            .or_else(|| self.migration_change(moves_links))
    }

    /// The change whose `retype` migration moves objects into `kind`, else
    /// (for a `retype` given for the whole set) the change whose scope
    /// holds the kind it moves them from.
    fn retype_change(&self, kind: &str) -> Option<usize> {
        self.migration_change(|m| matches!(m, Migration::Retype { to, .. } if to == kind)).or_else(|| {
            self.set.migrations.iter().find_map(|m| match m {
                Migration::Retype { kind: Some(from), to } if to == kind => {
                    self.scopes.iter().position(|s| s.kinds.contains(from))
                }
                _ => None,
            })
        })
    }

    /// Does change `c` alter `rule` for a kind through a property of a type
    /// of `above` (the kind's chain)? A closed kind refuses more once a
    /// property is deleted or renamed away; a property's definition judges
    /// values differently once put anew or changed.
    fn alters_property(&self, c: &SchemaChange, above: &BTreeSet<&str>, rule: KindRule) -> bool {
        match (c, rule) {
            (
                SchemaChange::DeleteProperty { object_type, .. } | SchemaChange::RenameProperty { object_type, .. },
                KindRule::Closed | KindRule::Any,
            ) => above.contains(object_type.as_str()),
            (SchemaChange::PutProperty { object_type, name, def, .. }, KindRule::Any) => {
                above.contains(object_type.as_str())
                    && self
                        .old
                        .object_types
                        .get(object_type)
                        .and_then(|t| t.properties.get(name))
                        .is_none_or(|old| value_rule(old) != value_rule(def))
            }
            _ => false,
        }
    }

    /// The change that alters `rule` for `kind`: the first put of it, of a
    /// type above it or of an interface it implements (in the new schema)
    /// that changes that rule ([`Self::alters`]), else the first property
    /// change on one of those types that does ([`Self::alters_property`]),
    /// else the first put of any of them, else the first change whose
    /// scope holds it, else the one that retypes objects into it
    /// ([`Self::retype_change`]). A put that only edits a description is
    /// not what an issue is about.
    fn kind_change(&self, kind: &str, rule: KindRule) -> Option<usize> {
        let chain = self.new.type_chain(kind);
        let above: BTreeSet<&str> = chain
            .iter()
            .map(|t| t.name.as_str())
            .chain(chain.iter().flat_map(|t| t.implements.iter().map(String::as_str)))
            .collect();
        let changes = &self.set.changes;
        changes
            .iter()
            .position(|c| self.alters(c, &above, rule))
            .or_else(|| changes.iter().position(|c| self.alters_property(c, &above, rule)))
            .or_else(|| {
                changes.iter().position(|c| match c {
                    SchemaChange::PutObjectType { name, .. } | SchemaChange::PutInterface { name, .. } => {
                        above.contains(name.as_str())
                    }
                    _ => false,
                })
            })
            .or_else(|| self.scopes.iter().position(|s| s.kinds.contains(kind)))
            .or_else(|| self.retype_change(kind))
    }

    /// The change that alters link type `rel`: a put of it, else a rename
    /// to it, else the first change whose scope holds it.
    fn rel_change(&self, rel: &str) -> Option<usize> {
        let changes = &self.set.changes;
        changes
            .iter()
            .position(|c| matches!(c, SchemaChange::PutLinkType { name, .. } if name == rel))
            .or_else(|| changes.iter().position(|c| matches!(c, SchemaChange::RenameLinkType { to, .. } if to == rel)))
            .or_else(|| self.scopes.iter().position(|s| s.rels.contains(rel)))
    }

    /// The first objects of `ents` the planner may read, as ids.
    fn entity_sample(&self, ents: &[&Entity]) -> Vec<String> {
        let mut ids: Vec<&str> = ents.iter().filter(|e| (self.can_read)(e)).map(|e| e.id.as_str()).collect();
        ids.sort_unstable();
        ids.into_iter().take(ISSUE_SAMPLES).map(str::to_string).collect()
    }

    /// The first `links` whose ends the planner may read, as `from -rel-> to`
    /// with `rel` the relation the migration leaves them in (the issue's: a
    /// renamed link type's or a `move_links` target's, not the stored name).
    fn link_sample(&self, links: &[&crate::model::Link], rel: &str) -> Vec<String> {
        let readable = |id: &str| self.g.get(id).is_some_and(|e| (self.can_read)(e));
        let mut out: Vec<String> = links
            .iter()
            .filter(|l| readable(&l.from) && readable(&l.to))
            .map(|l| format!("{} -{rel}-> {}", l.from, l.to))
            .collect();
        out.sort_unstable();
        out.truncate(ISSUE_SAMPLES);
        out
    }

    /// Stored objects a retype migration moves to a kind other than their
    /// own: their rules change with their kind.
    fn moved_kinds(&self, view: &Projection<'_>) -> BTreeSet<&'g str> {
        view.fixes
            .iter()
            .filter(|(_, f)| !f.delete && f.retype.is_some())
            .filter_map(|(id, f)| self.g.get(id).filter(|e| f.retype.as_deref() != Some(self.old_kind(&e.kind))))
            .map(|e| e.kind.as_str())
            .collect()
    }

    /// Stored objects of the stored kinds `wanted` accepts (under their old
    /// name), and of the kinds in `moved`.
    fn stored_of(&self, wanted: impl Fn(&str) -> bool, moved: &BTreeSet<&str>) -> Vec<&'g Entity> {
        let kinds: Vec<&'g String> =
            self.g.kinds().map(|(k, _)| k).filter(|k| wanted(self.old_kind(k)) || moved.contains(k.as_str())).collect();
        kinds.into_iter().flat_map(|k| self.g.of_kind(k)).collect()
    }

    /// Stored objects whose links the migration may change, or whose kind
    /// decides anew the bounds that hold them: the ends of the links it
    /// deletes or moves into another relation, the other ends of the links
    /// of the objects it deletes, and the objects it moves to another kind.
    /// A rename moves objects and links under their new names and changes
    /// no count, so the objects it alone moves are left out.
    fn touched(&self, view: &Projection<'_>) -> Vec<&'g Entity> {
        let g = self.g;
        let mut out: BTreeMap<&'g str, &'g Entity> = BTreeMap::new();
        let mut add = |id: &str| {
            if let Some(e) = g.get(id) {
                out.insert(e.id.as_str(), e);
            }
        };
        for (from, _, to) in &view.del {
            add(from);
            add(to);
        }
        for (&(from, rel, to), &target) in &view.moves {
            if self.stored_rel(target) != rel {
                add(from);
                add(to);
            }
        }
        for (id, f) in view.fixes {
            if f.delete {
                for (_, other) in g.out_edges(id).iter().chain(g.in_edges(id)) {
                    add(other);
                }
            } else if let Some(to) = &f.retype
                && g.get(id).is_some_and(|e| to != self.old_kind(&e.kind))
            {
                add(id);
            }
        }
        out.into_values().collect()
    }

    /// `closed` in effect where it was not (section 4.4): a kind closed now
    /// that was not, or closed before and now declaring fewer properties
    /// (a property removed from a closed kind is undeclared there, however
    /// a bare `acknowledge` keeps its values), or a closed kind a retype
    /// moves objects into. Its objects holding properties the kind does not
    /// declare, `visibility` and `acl` aside, are issues, one per (kind,
    /// property), unless they stay in their kind and held the property
    /// while it was closed and did not declare it (an object a retype moves
    /// is written anew in its new kind, whose rule never accepted what it
    /// brings). A property is named only to a planner who may read an
    /// object holding it (D10); the rest of a kind's are one issue that
    /// names none. A stored plan names none: it holds one text per kind and
    /// list, over the kind's holders that end up there ([`Neutral`]).
    fn closed_issues(&self, view: &Projection<'_>) -> Vec<TypedIssue<'g>> {
        let narrows = |k: &str| self.old.all_props(k).iter().any(|(p, _)| self.new.prop_def(k, p).is_none());
        let tightened: BTreeSet<&str> = self
            .new
            .object_types
            .keys()
            .map(String::as_str)
            .filter(|k| self.new.is_closed(k) && (!self.old.is_closed(k) || narrows(k)))
            .collect();
        let moved = self.moved_kinds(view);
        if tightened.is_empty() && moved.is_empty() {
            return Vec::new();
        }
        let mut found: BTreeMap<(String, String), Vec<&'g Entity>> = BTreeMap::new();
        for e in self.stored_of(|k| tightened.contains(k), &moved) {
            let Some(kind) = view.kind(e) else { continue };
            if !self.new.is_closed(kind) {
                continue;
            }
            let was = self.old_kind(&e.kind);
            let stays = kind == was && self.old.is_closed(was);
            for prop in view.props(e) {
                let undeclared = !ROW_ACCESS_PROPS.contains(&prop) && self.new.prop_def(kind, prop).is_none();
                let before = stays && self.old.prop_def(was, prop).is_none();
                if undeclared && !before {
                    found.entry((kind.to_string(), prop.to_string())).or_default().push(e);
                }
            }
        }
        // A kind whose rule tightens is that change's issue; one whose rule
        // stays is the issue of the retype that moves objects into it.
        let change = |kind: &str| {
            if tightened.contains(kind) {
                self.kind_change(kind, KindRule::Closed)
            } else {
                self.retype_change(kind).or_else(|| self.kind_change(kind, KindRule::Closed))
            }
        };
        // A stored plan says one text per kind and list, over the objects of
        // the kind's issues that end up there, named or not
        // ([`neutral_texts`]), so its counts are the kind's.
        let stored = |kind: &str, ents: &[&'g Entity]| Neutral {
            kind: kind.to_string(),
            holders: ents.iter().map(|e| e.id.as_str()).collect(),
            texts: unnamed_undeclared,
        };
        let mut issues = Vec::new();
        let mut hidden: BTreeMap<String, Vec<(String, Vec<&'g Entity>)>> = BTreeMap::new();
        for ((kind, prop), ents) in found {
            if !ents.iter().any(|e| (self.can_read)(e)) {
                hidden.entry(kind).or_default().push((prop, ents));
                continue;
            }
            let n = ents.len();
            issues.push(TypedIssue {
                check: "undeclared_property",
                change: change(&kind),
                reason: format!("{n} {kind} entities hold {prop}, which closed {kind} does not declare"),
                kept: format!("{n} {kind} entities keep undeclared {prop} (acknowledged undeclared_property)"),
                neutral: Some(stored(&kind, &ents)),
                resolvers: "add drop_values or acknowledge with check undeclared_property",
                sample: self.entity_sample(&ents),
                remedy: Remedy::DropValues { kind, props: vec![(prop, ents)] },
            });
        }
        for (kind, props) in hidden {
            let unread: Vec<&'g Entity> = props.iter().flat_map(|(_, ents)| ents.iter().copied()).collect();
            let neutral = stored(&kind, &unread);
            let holders = neutral.holders.iter().collect::<BTreeSet<_>>().len();
            let (reason, kept) = unnamed_undeclared(holders, &kind);
            issues.push(TypedIssue {
                check: "undeclared_property",
                change: change(&kind),
                reason,
                kept,
                neutral: Some(neutral),
                resolvers: "add drop_values or acknowledge with check undeclared_property",
                sample: Vec::new(),
                remedy: Remedy::DropValues { kind, props },
            });
        }
        issues
    }

    /// Link properties added or changed, or a link type closed (section
    /// 4.5): stored links holding a property that the new link type refuses
    /// and the old one accepted (a value that fitted, a name it accepted, a
    /// required property it did not ask for), whatever the link's other
    /// properties did before; and links a `move_links` moves into another
    /// link type, written there anew and so judged by all of its rules (the
    /// replay is not judged, D6).
    fn link_property_issues(&self, view: &Projection<'_>) -> Vec<TypedIssue<'g>> {
        let changed: HashMap<&str, (&LinkType, Option<&LinkType>, &str)> = self
            .new
            .link_types
            .values()
            .filter_map(|lt| {
                let old = self.old.link_types.get(&lt.name);
                let differs = match old {
                    Some(o) => rules_differ(&o.properties, &lt.properties) || (lt.closed && !o.closed),
                    None => !lt.properties.is_empty() || lt.closed,
                };
                differs.then(|| (lt.name.as_str(), (lt, old, self.stored_rel(&lt.name))))
            })
            .collect();
        let mut found: BTreeMap<String, Vec<&'g crate::model::Link>> = BTreeMap::new();
        if !changed.is_empty() {
            for l in self.g.links() {
                let Some(rel) = view.rel(l) else { continue };
                let Some((lt, old, stored)) = changed.get(rel) else { continue };
                let faults = link_prop_faults(lt, &l.props);
                if faults.is_empty() {
                    continue;
                }
                let moved_in = *stored != l.rel;
                let new_fault = || old.is_none_or(|o| !faults.is_subset(&link_prop_faults(o, &l.props)));
                if moved_in || new_fault() {
                    found.entry(rel.to_string()).or_default().push(l);
                }
            }
        }
        for (&(from, rel, to), &target) in &view.moves {
            if changed.contains_key(target) || self.stored_rel(target) == rel {
                continue;
            }
            let (Some(lt), Some(l)) = (self.new.link_types.get(target), self.g.get_link(from, rel, to)) else {
                continue;
            };
            if view.rel(l) == Some(target) && lt.check_props(&l.props).is_err() {
                found.entry(target.to_string()).or_default().push(l);
            }
        }
        found
            .into_iter()
            .map(|(rel, links)| {
                let n = links.len();
                // A rule that changes is its change's issue; links moved
                // into a rule that stays are the issue of the migration.
                let change = if changed.contains_key(rel.as_str()) {
                    self.rel_change(&rel).or_else(|| self.link_migration_change(&rel, self.stored_rel(&rel)))
                } else {
                    self.link_migration_change(&rel, self.stored_rel(&rel)).or_else(|| self.rel_change(&rel))
                };
                TypedIssue {
                    check: "link_properties",
                    change,
                    reason: format!("{n} {rel} links hold properties that link type {rel} does not accept"),
                    kept: format!("{n} {rel} links keep properties that do not fit (acknowledged link_properties)"),
                    neutral: None,
                    resolvers: "add delete_links or acknowledge with check link_properties",
                    sample: self.link_sample(&links, &rel),
                    remedy: Remedy::DeleteLinks {
                        links: links.iter().map(|l| link_key(l)).collect(),
                        rel,
                        keep_latest: false,
                    },
                }
            })
            .collect()
    }

    /// The links the migration leaves in `rel`, by the objects `end` counts
    /// them for.
    fn links_by_end(
        &self,
        view: &Projection<'_>,
        end: LinkEnd,
        rel: &str,
    ) -> HashMap<&'g str, Vec<&'g crate::model::Link>> {
        let mut out: HashMap<&'g str, Vec<&'g crate::model::Link>> = HashMap::new();
        for l in self.g.links().filter(|l| view.rel(l) == Some(rel)) {
            for id in end.ends(&l.from, &l.to) {
                out.entry(id).or_default().push(l);
            }
        }
        out
    }

    /// The stored links at `id` that the migration leaves in `rel`, counted
    /// at `end` (as the write judge counts them).
    fn links_now(&self, view: &Projection<'_>, end: LinkEnd, id: &str, rel: &str) -> Vec<&'g crate::model::Link> {
        let g = self.g;
        let out = || g.out_edges(id).iter().filter_map(|(r, to)| g.get_link(id, r, to));
        let inc = || g.in_edges(id).iter().filter_map(|(r, from)| g.get_link(from, r, id));
        let kept = |l: &&'g crate::model::Link| view.rel(l) == Some(rel);
        match end {
            LinkEnd::Source => out().filter(kept).collect(),
            LinkEnd::Target => inc().filter(kept).collect(),
            LinkEnd::Either => out().chain(inc()).filter(kept).collect(),
        }
    }

    /// The stored links of `stored_rel` at `id`, counted at `end`.
    fn count_before(&self, end: LinkEnd, id: &str, stored_rel: &str) -> usize {
        let n = |edges: &[(String, String)]| edges.iter().filter(|(r, _)| r == stored_rel).count();
        match end {
            LinkEnd::Source => n(self.g.out_edges(id)),
            LinkEnd::Target => n(self.g.in_edges(id)),
            LinkEnd::Either => n(self.g.out_edges(id)) + n(self.g.in_edges(id)),
        }
    }

    /// `card` or `inverse_card` (section 4.5) over the data as the migration
    /// leaves it: objects above a maximum (`maximum`), or below a minimum.
    /// Where a bound is new or tighter for an object (a new or lower
    /// maximum; a new or higher minimum, a kind newly an allowed end, or a
    /// bound that now counts another end), every object past it is an
    /// issue, those past the old bound too (their acknowledgement was for a
    /// looser one). Where the bound holds an object as before, the object is
    /// an issue only when the migration pushes it further past the bound
    /// than it was, the delta the write judge applies (D3): links it
    /// deletes, moves in or out, or loses with a deleted other end, and
    /// objects a retype moves under a bound. The replay is not judged (D6),
    /// so the plan is where this is caught. The maximums of one link type
    /// share the links their remedy deletes ([`extra_links`]).
    fn card_issues(&self, view: &Projection<'_>, maximum: bool) -> Vec<TypedIssue<'g>> {
        let mut out = Vec::new();
        let mut touched: Option<Vec<&'g Entity>> = None;
        for lt in self.new.link_types.values() {
            let old_lt = self.old.link_types.get(&lt.name);
            let old_bounds = old_lt.map(link_bounds).unwrap_or_default();
            let single = lt.cardinality == Cardinality::One && !lt.symmetric;
            let mut overs: Vec<Over<'g>> = Vec::new();
            for (end, field, card) in link_bounds(lt) {
                let old = old_bounds.iter().find(|(e, f, _)| *f == field && *e == end).copied();
                let stored_rel = self.stored_rel(&lt.name);
                let b = Bound { lt, old_lt, end, field, card, old, stored_rel };
                if !maximum {
                    out.extend(self.below_min(view, &b, &mut touched));
                } else if !(single && field == "card") {
                    // (A single-valued relation keeps one link per source:
                    // becoming one is its own issue, keep_latest, and
                    // linking again replaces the old link, a replay too.)
                    overs.extend(self.above_max(view, &b, &mut touched));
                }
            }
            if !overs.is_empty() {
                let extra = extra_links(&overs);
                for mut o in overs {
                    if let Remedy::DeleteLinks { links, .. } = &mut o.issue.remedy {
                        links.clone_from(&extra);
                    }
                    out.push(o.issue);
                }
            }
        }
        out
    }

    /// The objects above `b`'s maximum (see [`Self::card_issues`]), as one
    /// issue that `keep_latest` or `delete_links` resolves by deleting the
    /// oldest links beyond the maximum ([`extra_links`]).
    fn above_max(
        &self,
        view: &Projection<'_>,
        b: &Bound<'_>,
        touched: &mut Option<Vec<&'g Entity>>,
    ) -> Option<Over<'g>> {
        let max = b.card.max? as usize;
        let rel = b.lt.name.as_str();
        let tighter = b.old.is_none_or(|(_, _, o)| o.max.is_none_or(|om| max < om as usize));
        // A new or lower maximum holds every object with links of the
        // type; one as before, only the objects the migration touches.
        let mut over: Vec<(&'g Entity, Vec<&'g crate::model::Link>)> = Vec::new();
        if tighter {
            for (id, links) in self.links_by_end(view, b.end, rel) {
                if let Some(e) = self.g.get(id).filter(|_| links.len() > max) {
                    over.push((e, links));
                }
            }
        } else {
            for &e in touched.get_or_insert_with(|| self.touched(view)).iter() {
                let links = self.links_now(view, b.end, &e.id, rel);
                if links.len() > max && links.len() > self.count_before(b.end, &e.id, b.stored_rel) {
                    over.push((e, links));
                }
            }
        }
        if over.is_empty() {
            return None;
        }
        over.sort_by(|x, y| x.0.id.cmp(&y.0.id));
        let ents: Vec<&'g Entity> = over.iter().map(|(e, _)| *e).collect();
        let n = ents.len();
        let (has, field, card) = (card_words(b.end), b.field, b.card);
        // A bound that tightens is its change's issue; under one that stays,
        // the issue of the migration that pushes objects past it.
        let moved_in = || ents.iter().filter_map(|e| view.kind(e)).find_map(|k| self.retype_change(k));
        let change = if tighter {
            self.rel_change(rel).or_else(|| self.link_migration_change(rel, b.stored_rel))
        } else {
            self.link_migration_change(rel, b.stored_rel).or_else(moved_in).or_else(|| self.rel_change(rel))
        };
        let issue = TypedIssue {
            check: "card",
            change,
            reason: format!("{n} entities {has} more than {max} {rel} links ({field} {card})"),
            kept: format!("{n} entities keep more than {max} {rel} links (acknowledged card)"),
            neutral: None,
            resolvers: "add keep_latest, delete_links or acknowledge with check card",
            sample: self.entity_sample(&ents),
            remedy: Remedy::DeleteLinks { rel: rel.to_string(), links: Vec::new(), keep_latest: true },
        };
        Some(Over { end: b.end, max, over, issue })
    }

    /// The objects below `b`'s minimum (see [`Self::card_issues`]), as one
    /// issue that only fixing the data or an acknowledgement resolves.
    fn below_min(
        &self,
        view: &Projection<'_>,
        b: &Bound<'_>,
        touched: &mut Option<Vec<&'g Entity>>,
    ) -> Option<TypedIssue<'g>> {
        let min = b.card.min as usize;
        if min == 0 {
            return None;
        }
        let rel = b.lt.name.as_str();
        let held_before =
            |kind: &str| b.old.zip(b.old_lt).is_some_and(|((end, _, _), o)| end.allows(self.old, o, kind));
        // The minimum the old schema held a stored object to.
        let old_min = |e: &Entity| match b.old {
            Some((_, _, o)) if held_before(self.old_kind(&e.kind)) => o.min as usize,
            _ => 0,
        };
        let newly_allowed: Vec<&str> = self
            .new
            .object_types
            .keys()
            .map(String::as_str)
            .filter(|k| b.end.allows(self.new, b.lt, k) && !held_before(k))
            .collect();
        let raised = b.old.is_none_or(|(_, _, o)| b.card.min > o.min);
        // A new or higher minimum, or kinds newly held to it, hold every
        // object of an allowed kind; one as before, only the objects the
        // migration touches.
        let scan = raised || !newly_allowed.is_empty();
        let scanned = scan.then(|| self.links_by_end(view, b.end, rel));
        let all: Vec<&'g Entity>;
        let candidates: &[&'g Entity] = if scan {
            all = self.stored_of(|k| b.end.allows(self.new, b.lt, k), &self.moved_kinds(view));
            &all
        } else {
            touched.get_or_insert_with(|| self.touched(view))
        };
        let mut under: Vec<&'g Entity> = Vec::new();
        for &e in candidates {
            let Some(kind) = view.kind(e) else { continue };
            if !b.end.allows(self.new, b.lt, kind) {
                continue;
            }
            let now = match &scanned {
                Some(m) => m.get(e.id.as_str()).map_or(0, Vec::len),
                None => self.links_now(view, b.end, &e.id, rel).len(),
            };
            if now < min && (min > old_min(e) || now < self.count_before(b.end, &e.id, b.stored_rel)) {
                under.push(e);
            }
        }
        if under.is_empty() {
            return None;
        }
        under.sort_by(|x, y| x.id.cmp(&y.id));
        let n = under.len();
        let (has, field, card) = (card_words(b.end), b.field, b.card);
        Some(TypedIssue {
            check: "card",
            change: self.min_change(view, b, raised, &newly_allowed, &under),
            reason: format!("{n} entities {has} fewer than {min} {rel} links ({field} {card})"),
            kept: format!("{n} entities keep fewer than {min} {rel} links (acknowledged card)"),
            neutral: None,
            resolvers: "fix the data first, or add acknowledge with check card",
            sample: self.entity_sample(&under),
            remedy: Remedy::Nothing,
        })
    }

    /// The change a minimum's issue is attributed to: a new or higher
    /// minimum, or ends the link type now names, are the link type's
    /// change; kinds newly held to it by their own hierarchy (a new
    /// `extends` or `implements`), that kind's change; under a minimum that
    /// holds its objects as before, the migration that takes their links
    /// away or retypes them under it.
    fn min_change(
        &self,
        view: &Projection<'_>,
        b: &Bound<'_>,
        raised: bool,
        newly_allowed: &[&str],
        under: &[&'g Entity],
    ) -> Option<usize> {
        let rel = b.lt.name.as_str();
        let by_kind = || newly_allowed.iter().find_map(|k| self.kind_change(k, KindRule::Place));
        let by_migration = || self.link_migration_change(rel, b.stored_rel);
        // Newly allowed by the link type's own lists, not by a kind's place
        // in the hierarchy: the old lists would not name the kind.
        let by_lists = b.old_lt.is_none_or(|o| newly_allowed.iter().any(|k| !b.end.allows(self.new, o, k)));
        if raised || (by_lists && !newly_allowed.is_empty()) {
            self.rel_change(rel).or_else(by_kind).or_else(by_migration)
        } else if !newly_allowed.is_empty() {
            by_kind().or_else(|| self.rel_change(rel)).or_else(by_migration)
        } else {
            by_migration().or_else(|| {
                // Each kind once, in the order its first object comes: the
                // lookups scan the change list, and many objects share a kind.
                let kinds = view.distinct_kinds(under);
                kinds
                    .iter()
                    .find_map(|k| self.retype_change(k))
                    .or_else(|| self.rel_change(rel))
                    .or_else(|| kinds.iter().find_map(|k| self.kind_change(k, KindRule::Any)))
            })
        }
    }

    /// The scopes (concrete kinds of `old`) of the old tuples within
    /// `members` ([`tuple_within`]): the old schema kept objects apart on
    /// `members` wherever one such scope holds them all. A reordered or an
    /// inherited tuple, or one over fewer of the members, is in effect there
    /// already.
    fn old_unique_scopes(&self, members: &[String]) -> Vec<BTreeSet<String>> {
        self.old
            .object_types
            .values()
            .filter(|t| t.unique.iter().any(|m| tuple_within(m, members)))
            .map(|t| self.old.concrete_kinds(&t.name).into_iter().collect())
            .collect()
    }

    /// Does the migration give an object of `scope` a new value of one of
    /// `members` (a `set_default` or a `convert`; a rename moves the stored
    /// value and gives none, a dropped value is exempt)?
    fn writes_member(&self, view: &Projection<'_>, members: &[String], scope: &BTreeSet<String>) -> bool {
        view.fixes.iter().filter(|(_, f)| !f.delete).any(|(id, f)| {
            f.set.iter().any(|(m, v)| {
                !v.is_null()
                    && members.contains(m)
                    && self.g.get(id).is_some_and(|e| {
                        let stored = f.moved.get(m).unwrap_or(m);
                        e.props.get(stored) != Some(v) && view.kind(e).is_some_and(|k| scope.contains(k))
                    })
            })
        })
    }

    /// The change that gives a member of a tuple of `scope` new values: the
    /// one whose scope holds the member and a kind of the scope, else the
    /// first carrying a `set_default` or a `convert`.
    fn member_change(&self, members: &[String], scope: &BTreeSet<String>) -> Option<usize> {
        self.scopes
            .iter()
            .position(|s| {
                s.property.as_ref().is_some_and(|p| members.contains(p)) && s.kinds.iter().any(|k| scope.contains(k))
            })
            .or_else(|| self.migration_change(writes_values))
    }

    /// A unique tuple in effect where it was not (section 4.3): added, its
    /// scope widened beyond each scope in which the old schema kept the same
    /// objects apart, or a member compared differently (as an instant or as
    /// text); or objects a retype moves into its scope, or that a
    /// `set_default` or `convert` gives a new member value (the replay is not
    /// judged, D6). The issue is the objects of one workspace that share it,
    /// except a group that one old scope held and whose objects shared the
    /// tuple before: this change did not make it.
    fn unique_issues(&self, view: &Projection<'_>) -> Vec<TypedIssue<'g>> {
        let moved = self.moved_kinds(view);
        let landed: BTreeSet<&str> = view
            .fixes
            .iter()
            .filter(|(_, f)| !f.delete)
            .filter_map(|(id, f)| Some((self.g.get(id)?, f.retype.as_deref()?)))
            .filter(|(e, to)| *to != self.old_kind(&e.kind))
            .map(|(_, to)| to)
            .collect();
        let mut out = Vec::new();
        for ty in self.new.object_types.values().filter(|t| !t.unique.is_empty()) {
            let scope: BTreeSet<String> = self.new.concrete_kinds(&ty.name).into_iter().collect();
            for members in ty.unique.iter().filter(|m| !m.is_empty()) {
                let olds = self.old_unique_scopes(members);
                let retimed = scope
                    .iter()
                    .any(|k| members.iter().any(|m| is_timestamp(self.new, k, m) != is_timestamp(self.old, k, m)));
                let covered = !retimed && olds.iter().any(|o| scope.is_subset(o));
                let lands = landed.iter().any(|k| scope.contains(*k));
                let writes = self.writes_member(view, members, &scope);
                if covered && !lands && !writes {
                    continue;
                }
                let key_now = |e: &Entity, kind: &str| -> Option<Vec<String>> {
                    members
                        .iter()
                        .map(|m| view.value(e, m).map(|v| unique_text(v, is_timestamp(self.new, kind, m)).into_owned()))
                        .collect()
                };
                let key_before = |e: &Entity| -> Option<Vec<String>> {
                    let kind = self.old_kind(&e.kind);
                    let fix = view.fixes.get(&e.id);
                    members
                        .iter()
                        .map(|m| {
                            let stored = fix.and_then(|f| f.moved.get(m)).unwrap_or(m);
                            let v = e.props.get(stored).filter(|v| !v.is_null())?;
                            Some(unique_text(v, is_timestamp(self.old, kind, m)).into_owned())
                        })
                        .collect()
                };
                let mut groups: BTreeMap<(&str, Vec<String>), Vec<&'g Entity>> = BTreeMap::new();
                for e in self.stored_of(|k| scope.contains(k), &moved) {
                    let Some(kind) = view.kind(e).filter(|k| scope.contains(*k)) else { continue };
                    if let Some(key) = key_now(e, kind) {
                        groups.entry((e.workspace.as_str(), key)).or_default().push(e);
                    }
                }
                // Per group, the members that share the tuple anew; and how
                // many of the groups' members shared it already, accepted.
                let mut sharing: Vec<&'g Entity> = Vec::new();
                let (mut count, mut prior) = (0, 0);
                for (_, group) in groups.into_iter().filter(|(_, members)| members.len() > 1) {
                    let accepted = self.accepted_before(&group, &olds, key_before);
                    if accepted.len() == group.len() {
                        continue;
                    }
                    count += 1;
                    prior += accepted.len();
                    // `accepted` is in ascending order (accepted_before).
                    sharing.extend(
                        group.iter().enumerate().filter(|(i, _)| accepted.binary_search(i).is_err()).map(|(_, e)| *e),
                    );
                }
                if sharing.is_empty() {
                    continue;
                }
                let n = sharing.len();
                let (name, tuple) = (&ty.name, members.join(", "));
                let landing = || landed.iter().filter(|k| scope.contains(**k)).find_map(|k| self.retype_change(k));
                let writing = || writes.then(|| self.member_change(members, &scope)).flatten();
                // A tuple in effect as before is the issue of the migration
                // that moves objects into it or writes their values; a new
                // or wider one, of the change that declares it.
                let tuples = |old: &ObjectType, def: &ObjectType| old.unique != def.unique;
                let change = if covered {
                    landing()
                        .or_else(writing)
                        .or_else(|| self.put_of(name, tuples))
                        .or_else(|| self.kind_change(name, KindRule::Unique))
                } else {
                    let gained: Vec<&String> = scope.iter().filter(|k| !olds.iter().any(|o| o.contains(*k))).collect();
                    self.put_of(name, tuples)
                        .or_else(|| gained.iter().find_map(|k| self.kind_change(k, KindRule::Unique)))
                        .or_else(|| {
                            landed
                                .iter()
                                .filter(|k| scope.contains(**k))
                                .find_map(|k| self.kind_change(k, KindRule::Unique))
                        })
                        .or_else(writing)
                        .or_else(|| self.kind_change(name, KindRule::Unique))
                };
                let groups = if count == 1 { "1 group".to_string() } else { format!("{count} groups") };
                let accepted = if prior > 0 { format!("; {prior} more accepted before") } else { String::new() };
                out.push(TypedIssue {
                    check: "unique_conflict",
                    change,
                    reason: format!(
                        "{n} entities share unique ({tuple}) of {name} in their workspace ({groups}{accepted})"
                    ),
                    kept: format!(
                        "{n} entities keep sharing unique ({tuple}) of {name} (acknowledged unique_conflict)"
                    ),
                    neutral: None,
                    resolvers: "fix the data first, or add acknowledge with check unique_conflict",
                    sample: self.entity_sample(&sharing),
                    remedy: Remedy::Nothing,
                });
            }
        }
        out
    }

    /// The members of `group` (objects of one workspace that share a tuple
    /// as the migration leaves them), by index, that shared it already where
    /// an old scope of `olds` kept them apart, and so were accepted then: the
    /// largest set of at least two with one key before (`key_before`) whose
    /// stored kinds one old scope holds. The others share the tuple anew (a
    /// retype moves them in, a migration writes their value, a wider scope
    /// takes them in), and only they are the change's issue, as the write
    /// judge would refuse only them. The indexes come in ascending order.
    fn accepted_before(
        &self,
        group: &[&'g Entity],
        olds: &[BTreeSet<String>],
        key_before: impl Fn(&Entity) -> Option<Vec<String>>,
    ) -> Vec<usize> {
        let befores: Vec<Option<Vec<String>>> = group.iter().map(|e| key_before(e)).collect();
        let mut best: Vec<usize> = Vec::new();
        for o in olds {
            let mut by_key: BTreeMap<&Vec<String>, Vec<usize>> = BTreeMap::new();
            for (i, e) in group.iter().enumerate() {
                if let Some(k) = &befores[i]
                    && o.contains(self.old_kind(&e.kind))
                {
                    by_key.entry(k).or_default().push(i);
                }
            }
            for same in by_key.into_values() {
                if same.len() >= 2 && same.len() > best.len() {
                    best = same;
                }
            }
        }
        best
    }

    /// Does the new schema still keep apart, within one scope, every kind
    /// that tuple `members` of old type `name` did: a tuple over the same
    /// or fewer members, on the type or on one above it? A reordered tuple,
    /// or one moved to a parent, drops nothing.
    fn unique_kept(&self, name: &str, members: &[String]) -> bool {
        let held: Vec<String> =
            self.old.concrete_kinds(name).into_iter().filter(|k| self.new.object_types.contains_key(k)).collect();
        self.new.object_types.values().any(|t| {
            t.unique.iter().any(|m| tuple_within(m, members)) && held.iter().all(|k| self.new.kind_is(k, &t.name))
        })
    }

    /// What the set removes or loosens among the enforced declarations,
    /// each with the change it belongs to (unique tuples dropped, closed
    /// types and link types opened, bounds dropped or loosened, link
    /// properties dropped or made optional, ranges widened, element types
    /// dropped or widened, `date` widened), and the warnings for the unique
    /// tuples a deleted property takes with it (each one, whether or not
    /// another tuple still keeps its objects apart).
    fn loosening(&self) -> (Vec<(usize, String)>, Vec<String>) {
        let mut out: Vec<(Option<usize>, String)> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        for (name, ty) in &self.new.object_types {
            let Some(old) = self.old.object_types.get(name) else { continue };
            for tuple in old.unique.iter().filter(|t| !t.is_empty()) {
                let text = format!("unique ({}) of {name}", tuple.join(", "));
                let dropped = !self.unique_kept(name, tuple);
                let deleted = (!ty.unique.contains(tuple))
                    .then(|| {
                        self.set.changes.iter().enumerate().find_map(|(i, c)| match c {
                            SchemaChange::DeleteProperty { object_type, name: p, .. }
                                if tuple.contains(p) && self.old.kind_is(name, object_type) =>
                            {
                                Some((i, format!("delete_property {object_type}.{p} drops {text}")))
                            }
                            _ => None,
                        })
                    })
                    .flatten();
                match deleted {
                    Some((i, warning)) => {
                        warnings.push(warning);
                        if dropped {
                            out.push((Some(i), format!("drops {text}")));
                        }
                    }
                    None if dropped => {
                        // The type keeps the tuple, but a kind it held left it:
                        // the change that moves that kind is the cause.
                        let left = ty
                            .unique
                            .iter()
                            .any(|m| tuple_within(m, tuple))
                            .then(|| {
                                self.old
                                    .concrete_kinds(name)
                                    .into_iter()
                                    .find(|k| self.new.object_types.contains_key(k) && !self.new.kind_is(k, name))
                            })
                            .flatten();
                        match left {
                            Some(k) => {
                                out.push((self.kind_change(&k, KindRule::Place), format!("takes {k} out of {text}")))
                            }
                            None => {
                                let at = self
                                    .put_of(name, |old, def| old.unique != def.unique)
                                    .or_else(|| self.kind_change(name, KindRule::Unique));
                                out.push((at, format!("drops {text}")))
                            }
                        }
                    }
                    None => {}
                }
            }
            if self.old.is_closed(name) && !self.new.is_closed(name) {
                out.push((self.kind_change(name, KindRule::Closed), format!("opens closed type {name}")));
            }
            for (p, def) in &ty.properties {
                let Some(before) = old.properties.get(p) else { continue };
                let at = self
                    .set
                    .changes
                    .iter()
                    .position(|c| {
                        matches!(c, SchemaChange::PutProperty { object_type, name: n, .. } if object_type == name && n == p)
                    })
                    .or_else(|| self.kind_change(name, KindRule::Any));
                for reason in property_loosening(before, def, &format!("{name}.{p}")) {
                    out.push((at, reason));
                }
            }
        }
        // A loosening that reaches a kind through its chain: an override of
        // a stricter inherited or interface definition, a move to a looser
        // parent or interface, a dropped override that exposes a looser
        // parent. It is named on the kind where it starts (its own
        // declaration or its own `extends` or `implements` changed); where
        // the definition comes from the same declaration before and after,
        // the passes over declarations name it.
        for (kind, ty) in &self.new.object_types {
            let Some(old_ty) = self.old.object_types.get(kind) else { continue };
            let moved = old_ty.extends != ty.extends || old_ty.implements != ty.implements;
            for (p, def) in self.new.all_props(kind) {
                let Some(before) = self.old.prop_def(kind, p) else { continue };
                let starts_here = moved || old_ty.properties.contains_key(p) != ty.properties.contains_key(p);
                if !starts_here || prop_owner(self.old, kind, p) == prop_owner(self.new, kind, p) {
                    continue;
                }
                let at = self
                    .set
                    .changes
                    .iter()
                    .position(|c| {
                        matches!(c, SchemaChange::PutProperty { object_type, name: n, .. } if object_type == kind && n == p)
                    })
                    .or_else(|| self.kind_change(kind, KindRule::Any));
                for reason in property_loosening(before, def, &format!("{kind}.{p}")) {
                    out.push((at, reason));
                }
            }
        }
        for (name, iface) in &self.new.interfaces {
            let Some(old) = self.old.interfaces.get(name) else { continue };
            let at = self
                .set
                .changes
                .iter()
                .position(|c| matches!(c, SchemaChange::PutInterface { name: n, .. } if n == name));
            for (p, def) in &iface.properties {
                if let Some(before) = old.properties.get(p) {
                    for reason in property_loosening(before, def, &format!("interface {name}.{p}")) {
                        out.push((at, reason));
                    }
                }
            }
        }
        for (name, lt) in &self.new.link_types {
            let Some(old) = self.old.link_types.get(name) else { continue };
            let at = self.rel_change(name);
            if old.closed && !lt.closed {
                out.push((at, format!("opens closed link type {name}")));
            }
            for (field, before, after) in
                [("card", old.card, lt.card), ("inverse_card", old.inverse_card, lt.inverse_card)]
            {
                out.extend(card_loosening(field, name, before, after).map(|r| (at, r)));
            }
            for (p, before) in &old.properties {
                match lt.properties.get(p) {
                    None => out.push((at, format!("drops link property {p} of {name}"))),
                    Some(def) => {
                        if before.required && !def.required {
                            out.push((at, format!("makes link property {p} of {name} optional")));
                        }
                        let owner = format!("link {name}.{p}");
                        for reason in property_loosening(before, def, &owner) {
                            out.push((at, reason));
                        }
                        // Every rule of a link property is enforced (D4).
                        for reason in link_property_loosening(before, def, &owner) {
                            out.push((at, reason));
                        }
                    }
                }
            }
        }
        // Every difference comes from some change; one the lookups miss is
        // still shown, on the first change.
        (out.into_iter().map(|(at, reason)| (at.unwrap_or(0), reason)).collect(), warnings)
    }
}

/// How a card reason words an object's links at `end`: "have", "are the
/// target of" or "take part in" (followed by "more than" or "fewer than").
fn card_words(end: LinkEnd) -> &'static str {
    match end {
        LinkEnd::Source => "have",
        LinkEnd::Target => "are the target of",
        LinkEnd::Either => "take part in",
    }
}

fn entity_issues(base: &Schema, new: &Schema, e: &Entity) -> Vec<Issue> {
    let mut out = Vec::new();
    let Some(ty) = new.object_types.get(&e.kind) else {
        if base.object_types.contains_key(&e.kind) {
            out.push(Issue::UnknownKind);
        }
        return out;
    };
    if let Some(s) = &e.state
        && !ty.states.is_empty()
        && !ty.states.contains(s)
    {
        out.push(Issue::BadState(s.clone()));
    }
    for (k, v) in &e.props {
        match new.prop_def(&e.kind, k) {
            Some(def) if !def.accepts(v) => {
                // A detector runs only where the effective rule differs
                // (TYPED.md section 7.1).
                let unchanged = base
                    .prop_def(&e.kind, k)
                    .is_some_and(|old| value_rule(old) == value_rule(def) && stored_before_rule(old, v));
                out.push(if unchanged && def.accepts_untyped(v) {
                    Issue::LegacyValue(k.clone())
                } else {
                    Issue::BadValue(k.clone())
                });
            }
            None if base.prop_def(&e.kind, k).is_some() => out.push(Issue::RemovedProperty(k.clone())),
            _ => {}
        }
    }
    for (k, def) in new.all_props(&e.kind) {
        let was_required = base.prop_def(&e.kind, k).is_some_and(|d| d.required);
        if def.required && !was_required && e.props.get(k).is_none_or(Value::is_null) {
            out.push(Issue::MissingRequired(k.clone()));
        }
    }
    out
}

fn summarize(base: &Schema, c: &SchemaChange) -> String {
    let verb = |exists: bool| if exists { "change" } else { "add" };
    match c {
        SchemaChange::PutObjectType { name, .. } => {
            format!("{} object type {name}", verb(base.object_types.contains_key(name)))
        }
        SchemaChange::DeleteObjectType { name, .. } => format!("delete object type {name}"),
        SchemaChange::RenameObjectType { from, to } => format!("rename object type {from} to {to}"),
        SchemaChange::PutProperty { object_type, name, def, .. } => format!(
            "{} property {object_type}.{name} ({})",
            verb(base.object_types.get(object_type).is_some_and(|t| t.properties.contains_key(name))),
            def.expected()
        ),
        SchemaChange::DeleteProperty { object_type, name, .. } => format!("delete property {object_type}.{name}"),
        SchemaChange::RenameProperty { object_type, from, to } => {
            format!("rename property {object_type}.{from} to {to}")
        }
        SchemaChange::PutLinkType { name, def, .. } => {
            let side = |v: &[String]| if v.is_empty() { "*".to_string() } else { v.join("|") };
            let mut out = format!(
                "{} link type {} -{name}-> {}",
                verb(base.link_types.contains_key(name)),
                side(&def.from),
                side(&def.to)
            );
            let before = base.link_types.get(name);
            let flag = |on: bool, was: Option<bool>, word: &str| match (on, was) {
                (true, Some(true)) | (true, None) => format!(" ({word})"),
                (true, Some(false)) => format!(" (now {word})"),
                (false, Some(true)) => format!(" (no longer {word})"),
                _ => String::new(),
            };
            out.push_str(&flag(def.transitive, before.map(|b| b.transitive), "transitive"));
            out.push_str(&flag(def.symmetric, before.map(|b| b.symmetric), "symmetric"));
            out
        }
        SchemaChange::DeleteLinkType { name, .. } => format!("delete link type {name}"),
        SchemaChange::RenameLinkType { from, to } => format!("rename link type {from} to {to}"),
        SchemaChange::PutInterface { name, .. } => {
            format!("{} interface {name}", verb(base.interfaces.contains_key(name)))
        }
        SchemaChange::DeleteInterface { name } => format!("delete interface {name}"),
        SchemaChange::PutActionType { name, .. } => {
            format!("{} action type {name}", verb(base.action_types.contains_key(name)))
        }
        SchemaChange::DeleteActionType { name } => format!("delete action type {name}"),
        SchemaChange::PutRule { def } => {
            format!("{} rule {} ({})", verb(base.rules.iter().any(|r| r.name == def.name)), def.name, def.describe())
        }
        SchemaChange::DeleteRule { name } => format!("delete rule {name}"),
        SchemaChange::PutShape { name, def } => {
            let target = match (&def.target, &def.target_subjects_of, &def.target_objects_of) {
                (Some(t), _, _) => format!("on {t}"),
                (_, Some(r), _) => format!("on subjects of {r}"),
                (_, _, Some(r)) => format!("on objects of {r}"),
                _ => format!("on {} listed ids", def.target_ids.len()),
            };
            let n = def.properties.len();
            format!(
                "{} shape {name} ({target}, {n} property {})",
                verb(base.shapes.contains_key(name)),
                if n == 1 { "shape" } else { "shapes" }
            )
        }
        SchemaChange::DeleteShape { name } => format!("delete shape {name}"),
        SchemaChange::PutAutomation { name, def } => {
            let t = def.change_trigger();
            let on = if t.kinds.is_empty() { "any kind".to_string() } else { t.kinds.join(", ") };
            let effects: Vec<String> = def
                .effects
                .iter()
                .map(|e| match (&e.action, &e.webhook) {
                    (Some(a), _) => format!("action {}", a.ty),
                    (_, Some(w)) => format!("webhook {}", w.endpoint),
                    _ => "?".into(),
                })
                .collect();
            format!(
                "{} automation {name} (on changes to {on}: {}; not enabled by this change)",
                verb(base.automations.contains_key(name)),
                effects.join(", ")
            )
        }
        SchemaChange::DeleteAutomation { name } => format!("delete automation {name}"),
        SchemaChange::PutMetric { name, .. } => format!("{} metric {name}", verb(base.metrics.contains_key(name))),
        SchemaChange::DeleteMetric { name } => format!("delete metric {name}"),
        SchemaChange::PutGlossaryTerm { section, word, target } => {
            format!("map '{word}' to {target} ({})", section_name(*section))
        }
        SchemaChange::DeleteGlossaryTerm { section, word } => format!("forget '{word}' ({})", section_name(*section)),
        SchemaChange::SetAnalysis { .. } => "replace the analysis settings".into(),
    }
}

/// Does `new` change what the stored links of a link type mean or allow
/// (endpoints, cardinality, symmetry, inverse, backing, link properties,
/// `closed`, `card`, `inverse_card`)? Flags such as `transitive` or
/// `dependency`, weights, labels and instructions leave the links alone.
fn link_data_changes(old: &LinkType, new: &LinkType) -> bool {
    let set = |v: &[String]| v.iter().cloned().collect::<BTreeSet<String>>();
    set(&old.from) != set(&new.from)
        || set(&old.to) != set(&new.to)
        || old.cardinality != new.cardinality
        || old.symmetric != new.symmetric
        || old.inverse != new.inverse
        || old.backing != new.backing
        || old.properties != new.properties
        || old.closed != new.closed
        || old.card != new.card
        || old.inverse_card != new.inverse_card
}

// ── likely renames ───────────────────────────────────────────────────────

/// Jaro-Winkler similarity of two strings, 0.0..=1.0.
fn jaro_winkler(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    let mut a_hit = vec![false; a.len()];
    let mut b_hit = vec![false; b.len()];
    let mut matches = 0usize;
    for (i, ca) in a.iter().enumerate() {
        let lo = i.saturating_sub(window);
        let hi = (i + window + 1).min(b.len());
        for j in lo..hi {
            if !b_hit[j] && b[j] == *ca {
                a_hit[i] = true;
                b_hit[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }
    let a_seq = a.iter().zip(&a_hit).filter(|(_, h)| **h).map(|(c, _)| c);
    let b_seq = b.iter().zip(&b_hit).filter(|(_, h)| **h).map(|(c, _)| c);
    let transpositions = a_seq.zip(b_seq).filter(|(x, y)| x != y).count() / 2;
    let m = matches as f64;
    let jaro = (m / a.len() as f64 + m / b.len() as f64 + (m - transpositions as f64) / m) / 3.0;
    let prefix = a.iter().zip(&b).take(4).take_while(|(x, y)| x == y).count() as f64;
    jaro + prefix * 0.1 * (1.0 - jaro)
}

/// The best similarity between any name or label of one definition and any
/// of the other (trigram Jaccard or Jaro-Winkler, whichever is higher).
fn name_similarity(a: &[&str], b: &[&str]) -> f64 {
    let mut best = 0.0f64;
    for x in a.iter().filter(|x| !x.is_empty()) {
        for y in b.iter().filter(|y| !y.is_empty()) {
            let (x, y) = (x.to_lowercase(), y.to_lowercase());
            let s = if x == y { 1.0 } else { (crate::text::similarity(&x, &y) as f64).max(jaro_winkler(&x, &y)) };
            best = best.max(s);
        }
    }
    best
}

/// Jaccard similarity with the shared and total counts; `None` when both
/// sets are empty (the signal is undefined).
fn jaccard<T: Ord>(a: &BTreeSet<T>, b: &BTreeSet<T>) -> Option<(f64, usize, usize)> {
    let union = a.union(b).count();
    if union == 0 {
        return None;
    }
    let shared = a.intersection(b).count();
    Some((shared as f64 / union as f64, shared, union))
}

fn names_of<'a>(it: impl IntoIterator<Item = &'a String>) -> BTreeSet<&'a str> {
    it.into_iter().map(String::as_str).collect()
}

/// `0.3 × name + 0.7 × structure`, where structure is the weighted mean of
/// the defined signals (renormalized); the name alone when none is defined.
fn rename_score(name: f64, signals: &[(f64, f64)]) -> f64 {
    let total: f64 = signals.iter().map(|(w, _)| w).sum();
    let score = if total > 0.0 {
        let structure = signals.iter().map(|(w, v)| w * v).sum::<f64>() / total;
        0.3 * name + 0.7 * structure
    } else {
        name
    };
    (score * 100.0).round() / 100.0
}

fn object_type_similarity(from: &str, old: &ObjectType, to: &str, new: &ObjectType) -> (f64, Vec<String>) {
    let name = name_similarity(&[from, &old.label], &[to, &new.label]);
    let mut evidence = vec![format!("name similarity {name:.2} ({from} vs {to})")];
    let mut signals = Vec::new();
    if let Some((j, shared, union)) = jaccard(&names_of(old.properties.keys()), &names_of(new.properties.keys())) {
        signals.push((0.4, j));
        evidence.push(format!("properties: {shared} of {union} names shared"));
    }
    if old.extends.is_some() || new.extends.is_some() || !old.implements.is_empty() || !new.implements.is_empty() {
        let same = old.extends == new.extends && names_of(&old.implements) == names_of(&new.implements);
        signals.push((0.15, if same { 1.0 } else { 0.0 }));
        evidence.push(if same { "same extends and implements" } else { "different extends or implements" }.into());
    }
    if let Some((j, shared, union)) = jaccard(&names_of(&old.states), &names_of(&new.states)) {
        signals.push((0.15, j));
        evidence.push(format!("states: {shared} of {union} shared"));
    }
    (rename_score(name, &signals), evidence)
}

fn link_type_similarity(from: &str, old: &LinkType, to: &str, new: &LinkType) -> (f64, Vec<String>) {
    let name = name_similarity(&[from, &old.label], &[to, &new.label]);
    let mut evidence = vec![format!("name similarity {name:.2} ({from} vs {to})")];
    // Empty endpoint lists mean "any kind": two empty lists agree.
    let side = |a: &[String], b: &[String]| jaccard(&names_of(a), &names_of(b)).map_or(1.0, |(j, _, _)| j);
    let (f, t) = (side(&old.from, &new.from), side(&old.to, &new.to));
    evidence.push(format!("endpoints: from {f:.2}, to {t:.2} alike"));
    let same_card = old.cardinality == new.cardinality;
    evidence.push(if same_card { "same cardinality" } else { "different cardinality" }.into());
    let flags = [old.dependency == new.dependency, old.transitive == new.transitive, old.symmetric == new.symmetric];
    let equal = flags.iter().filter(|x| **x).count();
    evidence.push(format!("dependency/transitive/symmetric: {equal} of 3 flags equal"));
    let signals = [(0.5, (f + t) / 2.0), (0.1, if same_card { 1.0 } else { 0.0 }), (0.1, equal as f64 / 3.0)];
    (coarse_score(name, &signals, &mut evidence), evidence)
}

/// [`rename_score`] for a section with coarse structure: the name alone
/// when it is below [`COARSE_NAME_FLOOR`].
fn coarse_score(name: f64, signals: &[(f64, f64)], evidence: &mut Vec<String>) -> f64 {
    if name < COARSE_NAME_FLOOR {
        evidence.push(format!(
            "names too far apart (below {COARSE_NAME_FLOOR:.2}) for the structure to count: the name alone scores it"
        ));
        rename_score(name, &[])
    } else {
        rename_score(name, signals)
    }
}

fn property_similarity(from: &str, old: &PropertyDef, to: &str, new: &PropertyDef) -> (f64, Vec<String>) {
    let name = name_similarity(&[from], &[to]);
    let mut evidence = vec![format!("name similarity {name:.2} ({from} vs {to})")];
    let same_type = old.ty == new.ty;
    evidence.push(if same_type {
        format!("same type ({})", old.expected())
    } else {
        format!("type {} vs {}", old.expected(), new.expected())
    });
    let mut signals = vec![(0.4, if same_type { 1.0 } else { 0.0 })];
    if let Some((j, shared, union)) = jaccard(&names_of(&old.values), &names_of(&new.values)) {
        signals.push((0.3, j));
        evidence.push(format!("values: {shared} of {union} shared"));
    }
    (coarse_score(name, &signals, &mut evidence), evidence)
}

/// Pairs at or above the threshold, assigned one-to-one, best score first.
fn assign_renames(mut candidates: Vec<LikelyRename>) -> Vec<LikelyRename> {
    candidates.retain(|c| c.score >= RENAME_THRESHOLD);
    candidates
        .sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.from.cmp(&b.from)).then_with(|| a.to.cmp(&b.to)));
    let mut used_from: BTreeSet<String> = BTreeSet::new();
    let mut used_to: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for c in candidates {
        if used_from.contains(&c.from) || used_to.contains(&c.to) {
            continue;
        }
        used_from.insert(c.from.clone());
        used_to.insert(c.to.clone());
        out.push(c);
    }
    out
}

/// Definitions the set deletes that look renamed to definitions it adds in
/// the same section: object types, link types, and the properties of one
/// object type. Explicit renames are not candidates.
fn likely_renames(base: &Schema, new: &Schema, set: &SchemaChangeSet) -> Vec<LikelyRename> {
    let mut explicit_from: BTreeSet<String> = BTreeSet::new();
    let mut explicit_to: BTreeSet<String> = BTreeSet::new();
    for c in &set.changes {
        let (section, from, to) = match c {
            SchemaChange::RenameObjectType { from, to } => ("object_types", from.clone(), to.clone()),
            SchemaChange::RenameLinkType { from, to } => ("link_types", from.clone(), to.clone()),
            SchemaChange::RenameProperty { object_type, from, to } => {
                ("properties", format!("{object_type}.{from}"), format!("{object_type}.{to}"))
            }
            _ => continue,
        };
        explicit_from.insert(format!("{section}/{from}"));
        explicit_to.insert(format!("{section}/{to}"));
    }
    let candidate = |section: &str, from: &str, to: &str| {
        !explicit_from.contains(&format!("{section}/{from}")) && !explicit_to.contains(&format!("{section}/{to}"))
    };
    let pair = |section: &str, from: String, to: String, (score, evidence): (f64, Vec<String>)| LikelyRename {
        section: section.into(),
        from,
        to,
        score,
        evidence,
    };
    let mut out = Vec::new();

    let mut cands = Vec::new();
    for (x, old) in base.object_types.iter().filter(|(k, _)| !new.object_types.contains_key(*k)) {
        for (y, def) in new.object_types.iter().filter(|(k, _)| !base.object_types.contains_key(*k)) {
            if candidate("object_types", x, y) {
                cands.push(pair("object_types", x.clone(), y.clone(), object_type_similarity(x, old, y, def)));
            }
        }
    }
    out.extend(assign_renames(cands));

    let mut cands = Vec::new();
    for (x, old) in base.link_types.iter().filter(|(k, _)| !new.link_types.contains_key(*k)) {
        for (y, def) in new.link_types.iter().filter(|(k, _)| !base.link_types.contains_key(*k)) {
            if candidate("link_types", x, y) {
                cands.push(pair("link_types", x.clone(), y.clone(), link_type_similarity(x, old, y, def)));
            }
        }
    }
    out.extend(assign_renames(cands));

    for (kind, old) in &base.object_types {
        let Some(cur) = new.object_types.get(kind) else { continue };
        let mut cands = Vec::new();
        for (x, xdef) in old.properties.iter().filter(|(k, _)| !cur.properties.contains_key(*k)) {
            for (y, ydef) in cur.properties.iter().filter(|(k, _)| !old.properties.contains_key(*k)) {
                let (from, to) = (format!("{kind}.{x}"), format!("{kind}.{y}"));
                if candidate("properties", &from, &to) {
                    cands.push(pair("properties", from, to, property_similarity(x, xdef, y, ydef)));
                }
            }
        }
        out.extend(assign_renames(cands));
    }
    out
}

/// `"<X> looks renamed to <Y> (score 0.82): use rename_object_type to keep its N entities"`.
fn rename_warning(base: &Schema, g: &Graph, r: &LikelyRename) -> String {
    let (op, n, what) = match r.section.as_str() {
        "object_types" => ("rename_object_type", g.of_kind(&r.from).count(), "entities"),
        "link_types" => ("rename_link_type", g.links().filter(|l| l.rel == r.from).count(), "links"),
        _ => {
            let (kind, prop) = r.from.split_once('.').unwrap_or((r.from.as_str(), ""));
            let kinds: Vec<&String> =
                g.kinds().map(|(k, _)| k).filter(|k| *k == kind || base.kind_is(k, kind)).collect();
            let n = kinds
                .iter()
                .map(|k| g.of_kind(k).filter(|e| e.props.get(prop).is_some_and(|v| !v.is_null())).count())
                .sum();
            ("rename_property", n, "values")
        }
    };
    format!("{} looks renamed to {} (score {:.2}): use {op} to keep its {n} {what}", r.from, r.to, r.score)
}

// ── consequences ─────────────────────────────────────────────────────────

/// The base signature a change is judged against, as spelled terms.
struct Signature {
    entities: HashSet<String>,
    classes: HashSet<String>,
    relations: HashSet<String>,
    props: HashSet<String>,
}

impl Signature {
    /// The names of `base` plus every entity of `before` (keywords and
    /// literals are always in).
    fn of(base: &Schema, before: &Closure) -> Self {
        let vocab = reason::vocabulary(base);
        let classes = base
            .object_types
            .keys()
            .chain(base.interfaces.keys())
            .chain(vocab.classes.iter())
            .map(|n| format!("#{n}"))
            .collect();
        let relations = base.link_types.keys().chain(vocab.relations.iter()).cloned().collect();
        let props = base
            .object_types
            .values()
            .flat_map(|t| t.properties.keys())
            .chain(base.interfaces.values().flat_map(|i| i.properties.keys()))
            .cloned()
            .collect();
        let mut entities = HashSet::new();
        for f in before.asserted() {
            for t in [&f.s, &f.o] {
                if t.starts_with('<') {
                    entities.insert(t.clone());
                }
            }
        }
        Self { entities, classes, relations, props }
    }

    fn term(&self, t: &str) -> bool {
        if t.starts_with('<') {
            self.entities.contains(t)
        } else if t.starts_with('#') {
            self.classes.contains(t)
        } else if let Some(p) = t.strip_prefix("prop.") {
            self.props.contains(p)
        } else {
            reason::KEYWORDS.contains(&t) || self.relations.contains(t)
        }
    }

    /// Are all terms of `f` in the signature? The object of a `state` or
    /// `prop.*` fact is a literal, and every literal is.
    fn covers(&self, f: &Fact) -> bool {
        let literal = f.p == "state" || f.p.starts_with("prop.");
        self.term(&f.s) && self.term(&f.p) && (literal || self.term(&f.o))
    }
}

/// The consequences of going from `before` to `after`, judged against the
/// vocabulary of `base`. With `same_data` (both closures read the same graph)
/// asserted `state` and `prop.*` facts are left out: they differ only by
/// what the rules of each schema read, not by what the store holds.
pub fn closure_consequences(
    base: &Schema,
    before: &Closure,
    after: &Closure,
    same_data: bool,
    means: &str,
) -> Consequences {
    let diff = before.diff(after);
    let data_read = |f: &Fact| same_data && (f.p == "state" || f.p.starts_with("prop."));
    let added: Vec<AddedFact> = diff.added.into_iter().filter(|a| !(a.rule.is_none() && data_read(&a.fact))).collect();
    let removed: Vec<Fact> = diff
        .removed
        .into_iter()
        .filter(|f| !(data_read(f) && before.contains(f) == Some(reason::Status::Asserted)))
        .collect();
    let sig = Signature::of(base, before);
    let mut by_rule: BTreeMap<String, usize> = BTreeMap::new();
    let mut witnesses = Vec::new();
    let mut over = 0;
    for a in &added {
        *by_rule.entry(a.rule.clone().unwrap_or_else(|| "asserted".into())).or_default() += 1;
        if sig.covers(&a.fact) {
            over += 1;
            if witnesses.len() < CONSEQUENCE_SAMPLES {
                witnesses.push(a.clone());
            }
        }
    }
    // A refused term drops facts from a closure: what it would add is not
    // seen, so conservativity is not shown.
    let refused = before.stats().refused + after.stats().refused;
    let verdict = match (diff.fixpoint_reached && refused == 0, over) {
        (false, _) => Conservativity::Undetermined,
        (true, 0) => Conservativity::Conservative,
        (true, _) => Conservativity::NotConservative,
    };
    Consequences {
        added: added.len(),
        removed: removed.len(),
        conservative: verdict == Conservativity::Conservative,
        verdict,
        new_over_existing_vocabulary: over,
        by_rule,
        samples_added: added.into_iter().take(CONSEQUENCE_SAMPLES).collect(),
        witnesses,
        samples_removed: removed.into_iter().take(CONSEQUENCE_SAMPLES).collect(),
        fixpoint_reached: diff.fixpoint_reached,
        refused,
        skipped: None,
        means: means.to_string(),
    }
}

/// A lower bound of the asserted facts a closure of `g` would hold: one per
/// visible entity and one per link between visible entities. Stops counting
/// past [`MAX_CONSEQUENCE_FACTS`].
fn asserted_floor(g: &Graph, can_read: &dyn Fn(&Entity) -> bool) -> usize {
    let visible: HashSet<&str> = g.entities().filter(|e| can_read(e)).map(|e| e.id.as_str()).collect();
    let mut n = visible.len();
    for l in g.links() {
        if n > MAX_CONSEQUENCE_FACTS {
            break;
        }
        if visible.contains(l.from.as_str()) && visible.contains(l.to.as_str()) {
            n += 1;
        }
    }
    n
}

fn too_large(n: usize) -> String {
    format!(
        "the graph holds at least {n} asserted facts in scope, more than {MAX_CONSEQUENCE_FACTS}: consequences are \
         not computed (conservativity is not shown)"
    )
}

/// The consequences of replacing schema `base` with `new` over graph `g`, as
/// `can_read` sees it.
pub fn schema_consequences(base: &Schema, new: &Schema, g: &Graph, can_read: &dyn Fn(&Entity) -> bool) -> Consequences {
    prepare_schema_consequences(base, new, g, can_read, None).finish(base).0
}

/// The closure before a schema change: one already computed, or the facts
/// to compute it from.
pub(crate) enum Before {
    Cached(Arc<Closure>),
    Pending(reason::Prepared),
}

/// The consequences of a schema change with the graph already read: the
/// rules run in [`ConsequenceJob::finish`], which needs no read guard.
pub(crate) enum ConsequenceJob {
    Done(Consequences),
    Run { before: Before, after: reason::Prepared },
}

/// Collect what the two closures of [`schema_consequences`] read (under the
/// caller's read guard); `cached` is the closure of `base` for the same
/// reader and graph, when one is at hand.
pub(crate) fn prepare_schema_consequences(
    base: &Schema,
    new: &Schema,
    g: &Graph,
    can_read: &dyn Fn(&Entity) -> bool,
    cached: Option<Arc<Closure>>,
) -> ConsequenceJob {
    let floor = asserted_floor(g, can_read);
    if floor > MAX_CONSEQUENCE_FACTS {
        return ConsequenceJob::Done(Consequences::skipped(too_large(floor), SCHEMA_CONSEQUENCES_MEANS));
    }
    let opts = ReasonOptions::default();
    let before = match cached {
        Some(c) => Before::Cached(c),
        None => Before::Pending(reason::prepare(base, g, &opts, can_read)),
    };
    let asserted = match &before {
        Before::Cached(c) => c.asserted().len(),
        Before::Pending(p) => p.asserted(),
    };
    if asserted > MAX_CONSEQUENCE_FACTS {
        return ConsequenceJob::Done(Consequences::skipped(too_large(asserted), SCHEMA_CONSEQUENCES_MEANS));
    }
    ConsequenceJob::Run { before, after: reason::prepare(new, g, &opts, can_read) }
}

impl ConsequenceJob {
    /// Run the closures and compare them; also returns the `before` closure
    /// when this job computed it (for the caller to cache).
    pub(crate) fn finish(self, base: &Schema) -> (Consequences, Option<Arc<Closure>>) {
        match self {
            ConsequenceJob::Done(c) => (c, None),
            ConsequenceJob::Run { before, after } => {
                let (before, fresh) = match before {
                    Before::Cached(c) => (c, false),
                    Before::Pending(p) => (Arc::new(p.run()), true),
                };
                let after = after.run();
                let c = closure_consequences(base, &before, &after, true, SCHEMA_CONSEQUENCES_MEANS);
                (c, fresh.then_some(before))
            }
        }
    }
}

/// The consequences of a data edit under one schema: graph `before` as
/// `can_before` sees it against graph `after` as `can_after` sees it.
pub fn data_consequences(
    schema: &Schema,
    before: &Graph,
    after: &Graph,
    can_before: &dyn Fn(&Entity) -> bool,
    can_after: &dyn Fn(&Entity) -> bool,
) -> Consequences {
    let floor = asserted_floor(before, can_before).max(asserted_floor(after, can_after));
    if floor > MAX_CONSEQUENCE_FACTS {
        return Consequences::skipped(too_large(floor), ACTION_CONSEQUENCES_MEANS);
    }
    let opts = ReasonOptions::default();
    let b = reason::closure(schema, before, &opts, can_before);
    let a = reason::closure(schema, after, &opts, can_after);
    closure_consequences(schema, &b, &a, false, ACTION_CONSEQUENCES_MEANS)
}

// ── risk ─────────────────────────────────────────────────────────────────

/// The risk word of a plan and its reasons, most severe first.
///
/// * `high`: the change is breaking, a breaking effect has no migration, or
///   a lock is violated without override.
/// * `medium`: a change deletes or renames a definition, removes or loosens
///   an enforced declaration (docs/design/TYPED.md section 7.1), a lock is
///   overridden, a fact the current schema entails disappears, or the change
///   is not shown to be conservative (not conservative, skipped, or a run
///   stopped before its fixpoint).
/// * `low`: purely additive and conservative.
///
/// A plan that does not validate is `high`: it cannot be applied, and what
/// it would do is not shown.
pub fn assess_risk(plan: &SchemaPlan, set: &SchemaChangeSet) -> (Risk, Vec<String>) {
    let mut high = Vec::new();
    let mut medium = Vec::new();
    if !plan.valid {
        let n = plan.errors.len();
        high.push(format!(
            "the change set does not validate ({n} {}): it cannot be applied, and its effects are not shown",
            if n == 1 { "error" } else { "errors" }
        ));
    }
    if plan.breaking {
        for imp in plan.changes.iter().filter(|i| i.breaking) {
            high.push(breaking_risk(&format!("{} {}", imp.op, imp.target), &imp.reasons.join("; ")));
        }
        if high.is_empty() {
            high.push("breaking: the change invalidates data or vocabulary in use".into());
        }
    }
    if !plan.needs_migration.is_empty() {
        high.push(format!("{} breaking effects have no migration", plan.needs_migration.len()));
    }
    for v in &plan.locked_violations {
        let line = format!("{}/{} ({}, locked by {})", v.section, v.name, v.change, v.locked_by);
        if v.overridden {
            medium.push(format!("overrides the lock on {line}"));
        } else {
            high.push(format!("touches locked {line} without override"));
        }
    }
    for c in &set.changes {
        let op = c.op();
        if op.starts_with("delete_") || op.starts_with("rename_") {
            medium.push(format!("removes or moves a definition: {op} {}", c.target()));
        }
    }
    // A change that is not breaking lists only what it loosens (a breaking
    // one is named above with all its reasons).
    for imp in plan.changes.iter().filter(|i| !i.breaking && !i.reasons.is_empty()) {
        medium.push(loosening_risk(&format!("{} {}", imp.op, imp.target), &imp.reasons.join("; ")));
    }
    for f in plan.lint.iter().filter(|f| f.check == crate::lint::CLOSURE_CHANGED) {
        medium.push(format!("stops enabled {} until a person enables it again", f.target));
    }
    if let Some(c) = &plan.consequences {
        if c.removed > 0 {
            medium.push(format!("{} facts the closure holds now disappear from it", c.removed));
        }
        match c.verdict {
            Conservativity::Conservative => {}
            Conservativity::NotConservative => {
                let example = c.witnesses.first().map(|w| format!(", e.g. {}", w.fact)).unwrap_or_default();
                medium.push(format!(
                    "not conservative: {} added facts are stated purely in the current vocabulary{example}",
                    c.new_over_existing_vocabulary
                ));
            }
            Conservativity::Undetermined => medium.push(format!(
                "conservativity not shown: {}",
                match (&c.skipped, c.refused) {
                    (Some(why), _) => why.clone(),
                    (None, n) if n > 0 && c.fixpoint_reached => format!(
                        "{n} term(s) could not be spelled, so the facts naming them are left out of the closures"
                    ),
                    (None, _) => "a reasoning run stopped before its fixpoint".to_string(),
                }
            )),
        }
    } else {
        medium.push("conservativity not shown: the plan holds no consequences (it was planned without them)".into());
    }
    let risk = if !high.is_empty() {
        Risk::High
    } else if !medium.is_empty() {
        Risk::Medium
    } else {
        Risk::Low
    };
    high.extend(medium);
    (risk, high)
}

/// May a proposal's `override_locks` be honoured, as far as its proposer
/// goes? Only for an admin that is not an agent (the approver must be an
/// admin too).
pub(crate) fn proposer_may_override(r: &Proposer) -> bool {
    !r.agent && r.roles.iter().any(|x| matches!(x, Role::Admin | Role::System))
}

/// Fill a plan's lock violations and risk. The override is honoured only
/// when `may_override` (an admin) and the set asks for it.
pub(crate) fn assess(
    plan: &mut SchemaPlan,
    base: &Schema,
    set: &SchemaChangeSet,
    held: &[SchemaLock],
    may_override: bool,
) {
    plan.locked_violations = locks::violations(base, set, &plan.changes, held, set.override_locks && may_override);
    if set.override_locks && !may_override && !plan.locked_violations.is_empty() {
        plan.warnings.push(
            "override_locks is ignored: only admins may override schema locks (for a proposal, both its proposer \
             and its approver)"
                .into(),
        );
    }
    let (risk, reasons) = assess_risk(plan, set);
    plan.risk = risk;
    plan.risk_reasons = reasons;
}

// ── storage of versions ──────────────────────────────────────────────────

pub(crate) fn version_key(v: u64) -> String {
    format!("{v:012}")
}

fn read_head(store: &dyn Store) -> Result<Option<u64>> {
    Ok(store.kv_get(NS_SCHEMA, "head")?.and_then(|v| v.get("version").and_then(Value::as_u64)))
}

fn read_version(store: &dyn Store, v: u64) -> Result<Option<SchemaVersion>> {
    match store.kv_get(NS_VERSIONS, &version_key(v))? {
        Some(doc) => {
            let mut sv: SchemaVersion =
                serde_json::from_value(doc).map_err(|e| Error::Storage(format!("schema version {v}: {e}")))?;
            sv.schema.compile().map_err(|e| Error::Storage(format!("schema version {v} does not compile: {e}")))?;
            Ok(Some(sv))
        }
        None => Ok(None),
    }
}

/// The schema to open with: the stored head (live mode) or the config schema.
pub(crate) fn load_active(store: &dyn Store, config: &Schema, mode: SchemaMode) -> Result<(Schema, u64)> {
    let Some(head) = read_head(store)? else { return Ok((config.clone(), 0)) };
    let Some(sv) = read_version(store, head)? else {
        return Err(Error::Storage(format!("schema head points at missing version {head}")));
    };
    match mode {
        SchemaMode::Live => Ok((sv.schema, head)),
        SchemaMode::Config => Ok((config.clone(), head)),
    }
}

/// The stored head when it differs from `current` (another process moved it).
pub(crate) fn reload_active(
    store: &dyn Store,
    current: &crate::engine::ActiveSchema,
    mode: SchemaMode,
) -> Result<Option<crate::engine::ActiveSchema>> {
    let Some(head) = read_head(store)? else { return Ok(None) };
    if head == current.version {
        return Ok(None);
    }
    let schema = match mode {
        SchemaMode::Live => Arc::new(
            read_version(store, head)?.ok_or_else(|| Error::Storage(format!("missing schema version {head}")))?.schema,
        ),
        SchemaMode::Config => current.schema.clone(),
    };
    Ok(Some(crate::engine::ActiveSchema { schema, version: head }))
}

/// KV writes that store a version and move the head to it.
fn version_kv(sv: &SchemaVersion) -> Result<Vec<(String, String, Value)>> {
    Ok(vec![
        (NS_VERSIONS.into(), version_key(sv.version), serde_json::to_value(sv)?),
        (NS_SCHEMA.into(), "head".into(), json!({ "version": sv.version })),
    ])
}

fn config_kv(config: &Schema) -> Result<(String, String, Value)> {
    Ok((NS_SCHEMA.into(), "config".into(), json!({ "hash": fingerprint(config), "schema": config })))
}

/// How a version came about.
#[derive(Clone, Debug)]
pub(crate) struct VersionOrigin {
    pub source: &'static str,
    pub proposal: Option<String>,
    /// Extra KV committed with the version.
    pub kv: Vec<(String, String, Value)>,
    /// Config baseline to record (imports).
    pub config: Option<Schema>,
    /// Extra audit events committed with the version.
    pub events: Vec<crate::model::Event>,
    /// The proposal this version applies and the approval that applies it;
    /// the proposal is recorded as applied in the same transaction.
    pub approve: Option<(String, crate::proposals::Review, u32)>,
}

impl VersionOrigin {
    pub fn api() -> Self {
        Self::of("api")
    }

    pub fn of(source: &'static str) -> Self {
        Self { source, proposal: None, kv: Vec::new(), config: None, events: Vec::new(), approve: None }
    }
}

// ── the live schema API on the ontology ──────────────────────────────────

impl Ontology {
    fn schema_reader(&self, p: &Principal) -> Result<()> {
        if !p.allows(Access::Read) {
            return Err(Error::Denied(format!("{} has no read role", p.id)));
        }
        Ok(())
    }

    /// Store the first version or import changed schema files (called by `open`).
    pub(crate) fn bootstrap_schema(&self, config: Schema) -> Result<()> {
        let store = self.store().clone();
        let mode = self.options().schema_mode;
        let ctx = ActionContext::system(self.options().default_workspace.clone()).with_source("schema");
        // First open: store version 1, unless another process just did.
        self.transact(&ctx, |o, _| {
            let active = o.active_schema();
            if active.version != 0 {
                return Ok((Vec::new(), Extra::default(), ()));
            }
            let now = now_ms();
            let sv = SchemaVersion {
                version: 1,
                parent: None,
                ts: now,
                at: fmt_ts(now),
                actor: "system".into(),
                request_id: ctx.request_id.clone(),
                source: "config".into(),
                message: "initial schema from configuration".into(),
                proposal: None,
                changes: Vec::new(),
                diff: diff(&Schema::empty(), &config),
                breaking: false,
                migration: MigrationSummary::default(),
                schema: config.clone(),
            };
            let mut kv = version_kv(&sv)?;
            kv.push(config_kv(&config)?);
            let min_writer = config.min_writer().max(active.schema.min_writer());
            Ok((
                Vec::new(),
                Extra { kv, schema: Some((active.schema.clone(), 1)), min_writer, ..Default::default() },
                (),
            ))
        })?;
        let hash = fingerprint(&config);
        let baseline = store.kv_get(NS_SCHEMA, "config")?;
        let base_hash = baseline.as_ref().and_then(|b| b.get("hash")).and_then(Value::as_str).unwrap_or_default();
        if base_hash == hash {
            return Ok(());
        }
        match mode {
            SchemaMode::Config => {
                // Files are authoritative: record them as a version, data untouched.
                self.record_version(&ctx, config, "config", "schema files changed")
            }
            SchemaMode::Live => {
                let old: Option<Schema> =
                    baseline.and_then(|b| b.get("schema").cloned()).and_then(|v| Schema::from_json(v).ok());
                let changes = match &old {
                    Some(old) => changes_between(old, &config),
                    None => Vec::new(),
                };
                if changes.is_empty() {
                    let kv = vec![config_kv(&config)?];
                    let min_writer = config.min_writer();
                    self.transact(&ctx, |_, _| {
                        Ok((Vec::new(), Extra { kv: kv.clone(), min_writer, ..Default::default() }, ()))
                    })?;
                    return Ok(());
                }
                let set = SchemaChangeSet {
                    changes,
                    message: "schema files changed since the last import".into(),
                    ..Default::default()
                };
                let origin = VersionOrigin { config: Some(config), ..VersionOrigin::of("import") };
                match self.schema_commit(&ctx, set, origin) {
                    Ok(_) => self.set_import_error(None),
                    Err(e) => self.set_import_error(Some(format!(
                        "schema files changed but were not imported: {e}; the stored version stays active \
                         (re-run with the needed migrations through schema.apply)"
                    ))),
                }
                Ok(())
            }
        }
    }

    /// Record `schema` as a new version without data migration (config mode).
    fn record_version(&self, ctx: &ActionContext, schema: Schema, source: &'static str, message: &str) -> Result<()> {
        self.transact(ctx, |o, _| {
            let active = o.active_schema();
            if fingerprint(&active.schema) == fingerprint(&schema) && active.version > 0 {
                // Another process recorded the same files already.
                let kv = vec![config_kv(&schema)?];
                return Ok((Vec::new(), Extra { kv, min_writer: schema.min_writer(), ..Default::default() }, ()));
            }
            let previous = o.schema_at_version(active.version)?.schema;
            let now = now_ms();
            let version = active.version + 1;
            let sv = SchemaVersion {
                version,
                parent: Some(active.version),
                ts: now,
                at: fmt_ts(now),
                actor: ctx.principal.id.clone(),
                request_id: ctx.request_id.clone(),
                source: source.into(),
                message: message.into(),
                proposal: None,
                diff: diff(&previous, &schema),
                changes: changes_between(&previous, &schema),
                breaking: false,
                migration: MigrationSummary::default(),
                schema: schema.clone(),
            };
            let mut kv = version_kv(&sv)?;
            kv.push(config_kv(&schema)?);
            let reindex: Vec<String> = schema.object_types.keys().cloned().collect();
            let min_writer = schema.min_writer();
            Ok((
                Vec::new(),
                Extra {
                    kv,
                    schema: Some((Arc::new(schema.clone()), version)),
                    reindex,
                    min_writer,
                    ..Default::default()
                },
                (),
            ))
        })?;
        Ok(())
    }

    /// Live schema status: version, mode, counts, governance.
    pub fn schema_status(&self, p: &Principal) -> Result<SchemaStatus> {
        self.schema_reader(p)?;
        let a = self.active_schema();
        let s = &a.schema;
        Ok(SchemaStatus {
            version: a.version,
            mode: self.options().schema_mode,
            name: s.name.clone(),
            object_types: s.object_types.len(),
            link_types: s.link_types.len(),
            interfaces: s.interfaces.len(),
            action_types: s.action_types.len(),
            rules: s.rules.len(),
            shapes: s.shapes.len(),
            automations: s.automations.len(),
            metrics: s.metrics.len(),
            governance: self.options().governance.clone(),
            import_error: self.schema_import_error(),
        })
    }

    /// The active schema's typed core in the schema language
    /// ([`crate::dsl::render`], docs/design/TYPED.md section 8.4). Like
    /// [`Self::schema`] (the `schema.get` action), it checks no role: it
    /// prints a part of the document every caller can already read. An
    /// unknown focus kind is an error.
    pub fn schema_render(&self, options: &crate::dsl::RenderOptions) -> Result<crate::dsl::Rendered> {
        crate::dsl::render(&self.schema(), options)
    }

    /// Dry run: validate `set`, report its impact, the migration it implies,
    /// its consequences for entailment (as `p` may see the graph), the locks
    /// it touches, likely renames and its risk.
    pub fn schema_plan(&self, p: &Principal, set: &SchemaChangeSet) -> Result<SchemaPlan> {
        self.schema_plan_as(p, set, None)
    }

    /// [`Self::schema_plan`] for a proposal's change set: its override is
    /// honoured as the approval's commit honours it, only when the proposer
    /// is also an admin (and not an agent).
    pub(crate) fn schema_plan_as(
        &self,
        p: &Principal,
        set: &SchemaChangeSet,
        proposer: Option<&Proposer>,
    ) -> Result<SchemaPlan> {
        self.schema_reader(p)?;
        let held = locks::read_locks(&**self.store())?;
        let active = self.active_schema();
        let g = self.inner_graph_read();
        let revision = self.revision();
        let can = |e: &Entity| policy::visible(p, e, &g);
        let mut planned = plan(&active.schema, active.version, &g, set, self.options().strict, &can);
        self.check_migration(&g, &mut planned, p);
        let job = match &planned.schema {
            Some(new) => {
                let cached = self.cached_closure(p, &ReasonOptions::default(), revision, active.version);
                prepare_schema_consequences(&active.schema, new, &g, &can, cached)
            }
            None => ConsequenceJob::Done(Consequences::skipped(
                "the change set does not compile",
                SCHEMA_CONSEQUENCES_MEANS,
            )),
        };
        planned.plan.shapes = Some(match &planned.schema {
            Some(new) => plan_shapes(&active.schema, new, &g, &can),
            None => PlanShapes::skipped("the change set does not compile"),
        });
        // The facts are collected; the rules run without the read guard, so
        // a plan does not hold writers (and readers queued behind them) back.
        drop(g);
        self.check_automations(&active.schema, &mut planned)?;
        let (consequences, before) = job.finish(&active.schema);
        if let Some(before) = before {
            self.keep_closure(p, &ReasonOptions::default(), revision, active.version, before);
        }
        planned.plan.consequences = Some(consequences);
        let may_override = locks::can_manage(p) && proposer.is_none_or(proposer_may_override);
        assess(&mut planned.plan, &active.schema, set, &held, may_override);
        Ok(planned.plan)
    }

    /// The consequences of `set` against the active schema and graph now,
    /// with the schema version they were computed against (a commit computes
    /// them before it takes the write lock).
    fn consequences_now(&self, p: &Principal, set: &SchemaChangeSet) -> Option<(u64, Consequences)> {
        let active = self.active_schema();
        let new = apply_changes(&active.schema, &set.changes).ok()?;
        let g = self.inner_graph_read();
        let revision = self.revision();
        let cached = self.cached_closure(p, &ReasonOptions::default(), revision, active.version);
        let job = {
            let can = |e: &Entity| policy::visible(p, e, &g);
            prepare_schema_consequences(&active.schema, &new, &g, &can, cached)
        };
        drop(g);
        Some((active.version, job.finish(&active.schema).0))
    }

    /// The automation rules of a plan: the `max_automations` limit (only
    /// here, at apply and propose, never when a schema is loaded) and the
    /// enabled automations the change would stop (`plan.lint`).
    fn check_automations(&self, base: &Schema, planned: &mut Planned) -> Result<()> {
        let Some(new) = &planned.schema else { return Ok(()) };
        if let Err(e) = crate::automate::check_limit(base, new, self.options().max_automations) {
            planned.plan.errors.push(e.to_string().trim_start_matches("invalid: ").to_string());
            planned.plan.valid = false;
        }
        if new.automations.is_empty() && base.automations.is_empty() {
            return Ok(());
        }
        let enabled = Enablements::load(&**self.store())?;
        planned.plan.lint = crate::lint::closure_findings(base, new, &enabled);
        Ok(())
    }

    /// Stage the migration to surface validation errors in the plan. The
    /// staging error quotes stored values of the objects the migration
    /// writes; it is shown as it is only to a planner who may read every one
    /// of them, and as the neutral stored text otherwise (D10).
    fn check_migration(&self, g: &Graph, planned: &mut Planned, p: &Principal) {
        let (Some(schema), true) = (&planned.schema, planned.plan.valid) else { return };
        if planned.mutations.is_empty() {
            return;
        }
        let ws = self.options().default_workspace.clone();
        let ctx = migration_ctx(&ActionContext::new(p.clone(), ws.clone()));
        if let Err(e) = self.stage_only(g, schema, &ctx, planned.mutations.clone(), true) {
            let raw = format!("{MIGRATION_INVALID}: {e}");
            let shown = if reads_every_touched(p, g, &planned.mutations, &ws) { raw } else { unreadable_error(&raw) };
            planned.plan.errors.push(shown);
            planned.plan.valid = false;
        }
    }

    /// Apply a change set directly (roles in `governance.apply_roles`; never agents).
    pub fn schema_apply(&self, ctx: &ActionContext, set: SchemaChangeSet) -> Result<SchemaApplied> {
        self.authorize_schema_write(ctx, "schema.apply")?;
        self.schema_commit(ctx, set, VersionOrigin::api())
    }

    pub(crate) fn authorize_schema_write(&self, ctx: &ActionContext, action: &str) -> Result<()> {
        let gov = &self.options().governance;
        let reason = if self.options().schema_mode == SchemaMode::Config {
            Some("the schema is managed by configuration files (ontology.schema_mode = \"config\")".to_string())
        } else if !gov.live_edits && !ctx.principal.has(Role::System) {
            Some("live schema edits are disabled (governance.live_edits = false)".to_string())
        } else if !gov.can_apply(&ctx.principal) {
            Some(if ctx.principal.is_agent() {
                format!("{} is an agent: agents may propose schema changes but not apply them", ctx.principal.id)
            } else {
                format!(
                    "{} may not apply schema changes (needs one of: {}); file a proposal instead",
                    ctx.principal.id,
                    gov.apply_roles.iter().map(Role::as_str).collect::<Vec<_>>().join(", ")
                )
            })
        } else {
            None
        };
        match reason {
            Some(r) => {
                let mut ctx = ctx.clone();
                ctx.intent = Some(action.to_string());
                self.audit_denied(&ctx, &r, now_ms());
                Err(Error::Denied(r))
            }
            None => Ok(()),
        }
    }

    /// Plan and commit against the same state (retried when another process
    /// commits first). No authorization here: callers check it.
    pub(crate) fn schema_commit(
        &self,
        ctx: &ActionContext,
        set: SchemaChangeSet,
        origin: VersionOrigin,
    ) -> Result<SchemaApplied> {
        self.schema_commit_neutral(ctx, set, origin, &mut None)
    }

    /// [`Self::schema_commit`], leaving in `neutral`, when the plan cannot be
    /// applied, its refusal as a record that others read keeps it: naming
    /// nothing only the committer may read ([`SchemaPlan::stored_refusal`],
    /// D10). A failed proposal stores that text; the error returned is the
    /// committer's own.
    pub(crate) fn schema_commit_neutral(
        &self,
        ctx: &ActionContext,
        set: SchemaChangeSet,
        origin: VersionOrigin,
        neutral: &mut Option<String>,
    ) -> Result<SchemaApplied> {
        let mctx = migration_ctx(ctx);
        // A proposal's override is the proposer's request: it is honoured
        // only when both the proposer and the approver are admins, so an
        // agent cannot route an override through an approval.
        let proposer_may = match &origin.approve {
            Some((pid, _, _)) => self.load_proposal(pid).is_ok_and(|r| proposer_may_override(&r.proposer)),
            None => true,
        };
        let may_override = locks::can_manage(&ctx.principal) && proposer_may;
        // Two closures can take a while: compute them before the write lock,
        // and keep them only if the schema did not move in between.
        let early = self.consequences_now(&ctx.principal, &set);
        let (res, (info, plan)) = self.transact(&mctx, |o, g| {
            *neutral = None;
            let active = o.active_schema();
            let can = |e: &Entity| policy::visible(&ctx.principal, e, g);
            let mut planned = plan(&active.schema, active.version, g, &set, o.options().strict, &can);
            o.check_migration(g, &mut planned, &ctx.principal);
            o.check_automations(&active.schema, &mut planned)?;
            planned.plan.consequences = match &early {
                Some((v, c)) if *v == active.version => Some(c.clone()),
                Some(_) => Some(Consequences::skipped(
                    "the schema moved while the change was being committed; plan it again to see its consequences",
                    SCHEMA_CONSEQUENCES_MEANS,
                )),
                None => None,
            };
            let held = locks::read_locks(&**o.store())?;
            assess(&mut planned.plan, &active.schema, &set, &held, may_override);
            if !planned.plan.applicable() {
                *neutral = Some(planned.plan.stored_refusal().to_string());
                return Err(planned.plan.refusal());
            }
            if planned.plan.diff.is_empty() && planned.mutations.is_empty() {
                return Err(Error::invalid("the change set does not change the schema"));
            }
            let schema = planned.schema.take().expect("valid plans carry a schema");
            let now = now_ms();
            let version = active.version + 1;
            let sv = SchemaVersion {
                version,
                parent: Some(active.version),
                ts: now,
                at: fmt_ts(now),
                actor: ctx.principal.id.clone(),
                request_id: ctx.request_id.clone(),
                source: origin.source.into(),
                message: set.message.clone(),
                proposal: origin.proposal.clone(),
                changes: set.changes.clone(),
                diff: planned.plan.diff.clone(),
                breaking: planned.plan.breaking,
                migration: planned.plan.migration.clone(),
                schema: schema.clone(),
            };
            let mut kv = version_kv(&sv)?;
            kv.extend(origin.kv.iter().cloned());
            // The writer fence (D8): the new head, the change set stored
            // with it (an approved proposal's too), or a config baseline
            // stored with it, that uses typed declarations.
            let mut min_writer = schema.min_writer().max(set.min_writer());
            if let Some(c) = &origin.config {
                kv.push(config_kv(c)?);
                min_writer = min_writer.max(c.min_writer());
            }
            if let Some((pid, review, revision)) = &origin.approve {
                // Read the proposal inside the transaction: if another
                // approver applied it first, this attempt must not.
                let mut rec = o.load_proposal(pid)?;
                if rec.status != crate::proposals::ProposalStatus::Open {
                    return Err(Error::Conflict(
                        format!("proposal {pid} is {:?}, not open", rec.status).to_lowercase(),
                    ));
                }
                if rec.approvals().contains(&review.by.as_str()) {
                    return Err(Error::Conflict(format!("{} already approved {pid}", review.by)));
                }
                if rec.revision != *revision {
                    return Err(Error::Conflict(format!("proposal {pid} was revised; review it again")));
                }
                rec.reviews.push(review.clone());
                rec.status = crate::proposals::ProposalStatus::Applied;
                rec.applied_version = Some(version);
                rec.error = None;
                rec.updated_at = now;
                kv.push((crate::proposals::NS_PROPOSALS.into(), rec.id.clone(), serde_json::to_value(&rec)?));
            }
            let mut payload = json!({
                "version": version,
                "parent": active.version,
                "source": origin.source,
                "proposal": origin.proposal,
                "message": set.message,
                "changes": set.changes.iter().map(|c| format!("{} {}", c.op(), c.target())).collect::<Vec<_>>(),
                "diff": sv.diff.summary(),
                "breaking": sv.breaking,
                "migration": sv.migration,
                "risk": planned.plan.risk,
            });
            // Overridden locks are recorded with the change, and locks follow
            // the definitions they name: released on delete, moved on rename.
            // The event is read by every member of the workspace, so the
            // violations' reasons name nothing only the committer may read
            // (D10).
            let overridden = planned.plan.stored_overrides();
            if !overridden.is_empty() {
                let followed =
                    locks::follow(&planned.plan.locked_violations, &held, &schema, &ctx.principal.id, &fmt_ts(now));
                payload["override_locks"] = json!({
                    "by": ctx.principal.id,
                    "violations": overridden,
                    "released": followed.released,
                    "moved": followed.moved,
                });
                kv.extend(followed.kv);
            }
            // Renames reach outbound configuration in the same commit:
            // webhook endpoints' change filters follow renamed kinds and
            // relations (their version moves, so automations that reach them
            // are enabled again by a person).
            let renames = renames_of(&set.changes);
            let rewritten = rewrite_endpoint_filters(&**o.store(), &renames)?;
            if !rewritten.is_empty() {
                payload["webhook_filters"] = json!(rewritten.iter().map(|(_, k, _)| k).collect::<Vec<_>>());
            }
            kv.extend(rewritten);
            let event = o.event(ctx, &ctx.workspace, "schema.change", None, now, payload, Vec::new());
            let mut events = origin.events.clone();
            events.push(event);
            let extra = Extra {
                kv,
                redirects: planned.redirects.clone(),
                events,
                schema: Some((Arc::new(schema), version)),
                reindex: planned.reindex.clone(),
                renames,
                min_writer,
                // Migrations move and restore stored data (D6).
                replay: true,
                ..Default::default()
            };
            Ok((planned.mutations, extra, (SchemaVersionInfo::from(&sv), planned.plan)))
        })?;
        Ok(SchemaApplied { version: info, plan, revision: res.revision })
    }

    /// Schema versions, newest first.
    pub fn schema_history(&self, p: &Principal, limit: usize) -> Result<Vec<SchemaVersionInfo>> {
        self.schema_reader(p)?;
        let mut out: Vec<SchemaVersionInfo> = self
            .store()
            .kv_scan(NS_VERSIONS, "")?
            .into_iter()
            .rev()
            .take(limit)
            .filter_map(|(_, v)| serde_json::from_value::<SchemaVersion>(v).ok())
            .map(|sv| SchemaVersionInfo::from(&sv))
            .collect();
        out.sort_by_key(|v| std::cmp::Reverse(v.version));
        Ok(out)
    }

    pub(crate) fn schema_at_version(&self, version: u64) -> Result<SchemaVersion> {
        read_version(&**self.store(), version)?.ok_or_else(|| Error::not_found(format!("schema version {version}")))
    }

    /// One stored version with its full document.
    pub fn schema_version_get(&self, p: &Principal, version: u64) -> Result<SchemaVersion> {
        self.schema_reader(p)?;
        self.schema_at_version(version)
    }

    /// The version in force at `ts`.
    pub fn schema_as_of(&self, p: &Principal, ts: i64) -> Result<SchemaVersion> {
        self.schema_reader(p)?;
        let mut best: Option<SchemaVersion> = None;
        for (_, v) in self.store().kv_scan(NS_VERSIONS, "")? {
            if let Ok(sv) = serde_json::from_value::<SchemaVersion>(v)
                && sv.ts <= ts
                && best.as_ref().is_none_or(|b| sv.version > b.version)
            {
                best = Some(sv);
            }
        }
        let mut sv = best.ok_or_else(|| Error::not_found(format!("schema version at {}", fmt_ts(ts))))?;
        sv.schema.compile()?;
        Ok(sv)
    }

    /// Differences between two versions (`to` defaults to the active one).
    pub fn schema_diff(&self, p: &Principal, from: u64, to: Option<u64>) -> Result<SchemaDiff> {
        self.schema_reader(p)?;
        let a = self.schema_at_version(from)?.schema;
        let b = match to {
            Some(v) => self.schema_at_version(v)?.schema,
            None => (*self.schema()).clone(),
        };
        Ok(diff(&a, &b))
    }

    /// Make `version`'s schema the active one again (as a new version).
    pub fn schema_revert(
        &self,
        ctx: &ActionContext,
        version: u64,
        migrations: Vec<Migration>,
        dry_run: bool,
    ) -> Result<SchemaRevert> {
        let target = self.schema_at_version(version)?;
        let set = SchemaChangeSet {
            changes: changes_between(&self.schema(), &target.schema),
            message: format!("revert to schema version {version}"),
            migrations,
            expected_version: None,
            override_locks: false,
        };
        self.revert_with(ctx, set, "revert", dry_run)
    }

    /// Undo one version: apply the inverse of its diff on top of the active schema.
    pub fn schema_undo(
        &self,
        ctx: &ActionContext,
        version: u64,
        migrations: Vec<Migration>,
        dry_run: bool,
    ) -> Result<SchemaRevert> {
        let sv = self.schema_at_version(version)?;
        let parent = sv.parent.ok_or_else(|| Error::invalid(format!("version {version} has no parent to undo to")))?;
        let before = self.schema_at_version(parent)?.schema;
        let inverse = changes_between(&sv.schema, &before);
        let current = self.schema();
        // Only undo definitions the version touched, against what is active now.
        let mut changes = Vec::new();
        for c in inverse {
            let still = match &c {
                SchemaChange::PutObjectType { name, def, .. } => {
                    current.object_types.get(name).map(|d| json!(d)) != Some(json!(def))
                }
                SchemaChange::DeleteObjectType { name, .. } => current.object_types.contains_key(name),
                SchemaChange::PutLinkType { name, def, .. } => {
                    current.link_types.get(name).map(|d| json!(d)) != Some(json!(def))
                }
                SchemaChange::DeleteLinkType { name, .. } => current.link_types.contains_key(name),
                SchemaChange::DeleteInterface { name } => current.interfaces.contains_key(name),
                SchemaChange::DeleteActionType { name } => current.action_types.contains_key(name),
                SchemaChange::DeleteMetric { name } => current.metrics.contains_key(name),
                SchemaChange::DeleteRule { name } => current.rules.iter().any(|r| &r.name == name),
                SchemaChange::DeleteShape { name } => current.shapes.contains_key(name),
                SchemaChange::DeleteAutomation { name } => current.automations.contains_key(name),
                _ => true,
            };
            if still {
                changes.push(c);
            }
        }
        let set = SchemaChangeSet {
            changes,
            message: format!("undo schema version {version}"),
            migrations,
            expected_version: None,
            override_locks: false,
        };
        self.revert_with(ctx, set, "undo", dry_run)
    }

    fn revert_with(
        &self,
        ctx: &ActionContext,
        set: SchemaChangeSet,
        source: &'static str,
        dry_run: bool,
    ) -> Result<SchemaRevert> {
        if set.changes.is_empty() {
            return Err(Error::invalid("nothing to revert: the active schema already matches"));
        }
        if dry_run {
            let plan = self.schema_plan(&ctx.principal, &set)?;
            return Ok(SchemaRevert { changes: set.changes, plan: Some(plan), applied: None });
        }
        self.authorize_schema_write(ctx, &format!("schema.{source}"))?;
        let changes = set.changes.clone();
        let origin = VersionOrigin::of(source);
        let applied = self.schema_commit(ctx, set, origin)?;
        Ok(SchemaRevert { changes, plan: None, applied: Some(applied) })
    }
}

/// Result of a revert or undo (a dry run carries the plan).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemaRevert {
    pub changes: Vec<SchemaChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<SchemaPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<SchemaApplied>,
}

/// The kind and relation renames of a change set, for its change record.
fn renames_of(changes: &[SchemaChange]) -> Vec<crate::changes::Rename> {
    use crate::changes::{Rename, RenameWhat};
    changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::RenameObjectType { from, to } => {
                Some(Rename { what: RenameWhat::Kind, from: from.clone(), to: to.clone() })
            }
            SchemaChange::RenameLinkType { from, to } => {
                Some(Rename { what: RenameWhat::Rel, from: from.clone(), to: to.clone() })
            }
            _ => None,
        })
        .collect()
}

/// The `webhook.endpoint` values whose change filter names a renamed kind
/// (`filter.kinds`) or relation (`filter.rels`, also as `^rel`), rewritten to
/// the new names with their `version` bumped, as KV writes for the schema
/// commit. Endpoint values are read as JSON: onto-core does not own their
/// type, only the filter it defines ([`crate::changes::ChangeFilter`]).
pub(crate) fn rewrite_endpoint_filters(
    store: &dyn crate::store::Store,
    renames: &[crate::changes::Rename],
) -> Result<Vec<(String, String, Value)>> {
    use crate::changes::RenameWhat;
    if renames.is_empty() {
        return Ok(Vec::new());
    }
    let ns = crate::outbox::NS_WEBHOOK_ENDPOINT;
    let mut out = Vec::new();
    for (name, mut v) in store.kv_scan(ns, "")? {
        let Some(filter) = v.get_mut("filter").and_then(Value::as_object_mut) else { continue };
        let mut touched = false;
        for r in renames {
            let (key, inverse) = match r.what {
                RenameWhat::Kind => ("kinds", false),
                RenameWhat::Rel => ("rels", true),
            };
            let Some(list) = filter.get_mut(key).and_then(Value::as_array_mut) else { continue };
            for item in list.iter_mut() {
                let Some(text) = item.as_str() else { continue };
                let new = if text == r.from {
                    Some(r.to.clone())
                } else if inverse && text.strip_prefix('^') == Some(r.from.as_str()) {
                    Some(format!("^{}", r.to))
                } else {
                    None
                };
                if let Some(n) = new {
                    *item = Value::String(n);
                    touched = true;
                }
            }
        }
        if touched {
            let version = v.get("version").and_then(Value::as_u64).unwrap_or(0) + 1;
            v["version"] = json!(version);
            out.push((ns.to_string(), name, v));
        }
    }
    Ok(out)
}

/// Migrations run with system authority across workspaces, attributed to the caller.
pub(crate) fn migration_ctx(ctx: &ActionContext) -> ActionContext {
    let mut p = Principal::new(ctx.principal.id.clone(), vec![Role::System], vec!["*".into()]);
    p.entity = ctx.principal.entity.clone();
    let mut m = ctx.clone();
    m.principal = p;
    m.intent = Some("schema.migration".into());
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jaro_winkler_matches_reference_values() {
        let close = |a: &str, b: &str, want: f64| {
            let got = jaro_winkler(a, b);
            assert!((got - want).abs() < 0.005, "{a} vs {b}: {got} (want {want})");
        };
        close("martha", "marhta", 0.961);
        close("dixon", "dicksonx", 0.813);
        close("dwayne", "duane", 0.840);
        assert_eq!(jaro_winkler("same", "same"), 1.0);
        assert_eq!(jaro_winkler("abc", ""), 0.0);
        assert_eq!(jaro_winkler("abc", "xyz"), 0.0);
    }

    #[test]
    fn rename_scores_renormalize_undefined_signals() {
        assert_eq!(rename_score(0.5, &[]), 0.5, "no structure: the name alone");
        assert_eq!(rename_score(0.0, &[(0.4, 1.0)]), 0.7);
        assert_eq!(rename_score(1.0, &[(0.4, 1.0), (0.15, 0.0)]), 0.81);
        let a = ObjectType { properties: BTreeMap::from([("x".into(), PropertyDef::default())]), ..Default::default() };
        let (score, evidence) = object_type_similarity("bug", &a, "defect", &a.clone());
        assert!(score >= RENAME_THRESHOLD, "{score} {evidence:?}");
        assert!(evidence.iter().any(|e| e == "properties: 1 of 1 names shared"));
        let b = ObjectType { properties: BTreeMap::from([("y".into(), PropertyDef::default())]), ..Default::default() };
        assert!(object_type_similarity("bug", &a, "invoice", &b).0 < RENAME_THRESHOLD);
    }

    #[test]
    fn renames_are_assigned_one_to_one_best_first() {
        let r = |from: &str, to: &str, score: f64| LikelyRename {
            section: "object_types".into(),
            from: from.into(),
            to: to.into(),
            score,
            evidence: Vec::new(),
        };
        let out = assign_renames(vec![r("a", "x", 0.7), r("a", "y", 0.9), r("b", "y", 0.8), r("c", "z", 0.59)]);
        let pairs: Vec<(&str, &str)> = out.iter().map(|r| (r.from.as_str(), r.to.as_str())).collect();
        assert_eq!(pairs, [("a", "y")], "b loses y to a; a takes y, not x; c is below the threshold");
    }

    #[test]
    fn signature_covers_existing_names_keywords_and_literals() {
        let schema = Schema::enterprise();
        let before = reason::closure(&schema, &Graph::default(), &ReasonOptions::default(), &|_| true);
        let mut sig = Signature::of(&schema, &before);
        sig.entities.insert("<issue:1>".into());
        assert!(sig.covers(&Fact::new("<issue:1>", "depends_on", "<issue:1>")));
        assert!(sig.covers(&Fact::new("depends_on", "a", "transitive")));
        assert!(sig.covers(&Fact::new("<issue:1>", "prop.priority", "\"anything\"")));
        assert!(sig.covers(&Fact::new("<issue:1>", "state", "\"new\"")));
        assert!(sig.covers(&Fact::new("<issue:1>", "handled_by_team", "<issue:1>")), "rule-derived relation");
        assert!(!sig.covers(&Fact::new("<issue:1>", "a", "#brand_new")));
        assert!(!sig.covers(&Fact::new("<issue:2>", "depends_on", "<issue:1>")), "unknown entity");
        assert!(!sig.covers(&Fact::new("<issue:1>", "prop.unheard_of", "1")));
    }

    #[test]
    fn link_flag_edits_leave_links_alone() {
        let old = LinkType { from: vec!["a".into(), "b".into()], ..Default::default() };
        let flags = LinkType { from: vec!["b".into(), "a".into()], transitive: true, weight: 0.2, ..old.clone() };
        assert!(!link_data_changes(&old, &flags), "order of endpoints and flags do not matter");
        let narrowed = LinkType { from: vec!["a".into()], ..old.clone() };
        assert!(link_data_changes(&old, &narrowed));
        let single = LinkType { cardinality: Cardinality::One, ..old.clone() };
        assert!(link_data_changes(&old, &single));
    }

    #[test]
    fn typed_link_declarations_touch_links_and_instructions_do_not() {
        let old = LinkType { from: vec!["a".into()], ..Default::default() };
        let bounded = LinkType { card: Some(Card { min: 0, max: Some(1) }), ..old.clone() };
        let closed = LinkType { closed: true, ..old.clone() };
        let typed = LinkType { properties: BTreeMap::from([("since".into(), PropertyDef::default())]), ..old.clone() };
        for changed in [&bounded, &closed, &typed] {
            assert!(link_data_changes(&old, changed), "{changed:?}");
        }
        let guided = LinkType { instruction: "Link the owner.".into(), ..old.clone() };
        assert!(!link_data_changes(&old, &guided));
    }

    #[test]
    fn loosened_property_rules_are_named() {
        let old = PropertyDef { min: Some(0.0), max: Some(150.0), items: Some(PropType::Int), ..Default::default() };
        let wider = PropertyDef { min: Some(-1.5), ..Default::default() };
        assert_eq!(
            property_loosening(&old, &wider, "person.age"),
            [
                "lowers min of person.age from 0 to -1.5",
                "drops max 150 of person.age",
                "drops items (int) of person.age"
            ]
        );
        let narrower = PropertyDef { min: Some(1.0), max: Some(100.0), ..old.clone() };
        assert!(property_loosening(&old, &narrower, "person.age").is_empty());
        let card = |min, max| Some(Card { min, max });
        assert_eq!(card_loosening("card", "owns", card(1, Some(2)), None).as_deref(), Some("drops card 1..2 of owns"));
        assert_eq!(
            card_loosening("card", "owns", card(1, Some(2)), card(1, None)).as_deref(),
            Some("loosens card of owns from 1..2 to 1..")
        );
        assert_eq!(card_loosening("card", "owns", card(0, Some(2)), card(1, Some(2))), None, "tightened");
        assert_eq!(card_loosening("card", "owns", None, card(0, Some(2))), None, "added");
    }

    #[test]
    fn widened_types_are_named_and_equal_ones_are_not() {
        for (from, to) in [
            (PropType::Int, PropType::Float),
            (PropType::Date, PropType::String),
            (PropType::Date, PropType::Timestamp),
            (PropType::Enum, PropType::Text),
            (PropType::Bool, PropType::Json),
        ] {
            assert!(widens(from, to), "{from:?} to {to:?}");
        }
        for (from, to) in [
            (PropType::Float, PropType::Int),
            (PropType::String, PropType::Text),
            (PropType::String, PropType::Date),
            (PropType::Json, PropType::Json),
        ] {
            assert!(!widens(from, to), "{from:?} to {to:?}");
        }
        let ints = PropertyDef { ty: PropType::List, items: Some(PropType::Int), ..Default::default() };
        let floats = PropertyDef { items: Some(PropType::Float), ..ints.clone() };
        assert_eq!(property_loosening(&ints, &floats, "p.scores"), ["widens items of p.scores from int to float"]);
        assert!(property_loosening(&floats, &ints, "p.scores").is_empty(), "narrowed");
    }

    /// A stored object whose kind is its id's prefix (`person:a`).
    fn entity(id: &str) -> Entity {
        Entity {
            id: id.into(),
            kind: id.split_once(':').map(|(k, _)| k).unwrap_or_default().into(),
            workspace: "default".into(),
            title: id.into(),
            state: None,
            props: Map::new(),
            aliases: Vec::new(),
            provenance: None,
            created_at: 0,
            updated_at: 0,
            revision: 1,
        }
    }

    #[test]
    fn a_rename_alone_touches_no_object_for_the_bounds() {
        let base = Schema::from_toml(
            r#"
            [object_types.person]
            [object_types.project]
            [link_types.owns]
            from = ["person"]
            to = ["project"]
            [link_types.drives]
            from = ["person"]
            to = ["project"]
            "#,
        )
        .unwrap();
        let link = |from: &str, rel: &str, to: &str| crate::model::Link {
            from: from.into(),
            rel: rel.into(),
            to: to.into(),
            props: Map::new(),
            workspace: "default".into(),
            created_at: 0,
        };
        let mut g = Graph::default();
        for id in ["person:a", "person:b", "project:p1", "project:p2"] {
            g.put_entity(entity(id));
        }
        g.put_link(link("person:a", "owns", "project:p1"));
        g.put_link(link("person:b", "drives", "project:p2"));
        let set: SchemaChangeSet = serde_json::from_value(json!({ "changes": [
            { "op": "rename_object_type", "from": "person", "to": "member" },
            { "op": "rename_link_type", "from": "owns", "to": "holds" },
            { "op": "delete_link_type", "name": "drives", "migrations": [{ "action": "move_links", "to": "holds" }] }
        ] }))
        .unwrap();
        let new = apply_changes(&base, &set.changes).unwrap();
        let old = renamed_base(&base, &set);
        let scopes: Vec<Scope> = set.changes.iter().map(|c| scope_of(&base, &new, &g, c)).collect();
        let migs = normalize(&set);
        let can_read = |_: &Entity| true;
        let ev = Evolution::new(&old, &new, &g, &set, &scopes, &migs, &can_read);
        // The renames retype both people and move a -owns-> p1; only the
        // move of drives into holds can change a count.
        let fixes: BTreeMap<Id, Fix> = ["person:a", "person:b"]
            .into_iter()
            .map(|id| (id.to_string(), Fix { retype: Some("member".into()), ..Default::default() }))
            .collect();
        let key = |f: &str, r: &str, t: &str| (f.to_string(), r.to_string(), t.to_string());
        let moves = BTreeMap::from([
            (key("person:a", "owns", "project:p1"), "holds".to_string()),
            (key("person:b", "drives", "project:p2"), "holds".to_string()),
        ]);
        let del = BTreeSet::new();
        let view = Projection::new(&fixes, &del, &moves);
        let touched: Vec<&str> = ev.touched(&view).into_iter().map(|e| e.id.as_str()).collect();
        assert_eq!(touched, ["person:b", "project:p2"]);
    }

    /// A plan whose one change closes vendor over 10 readable holders of
    /// color and 1 unreadable holder of a property it may not name: the
    /// private texts the planner gives, as resolution leaves them.
    fn plan_with_merging_counts() -> SchemaPlan {
        let named = "10 vendor entities hold color, which closed vendor does not declare".to_string();
        let hidden = "1 vendor entities hold properties that closed vendor does not declare".to_string();
        let neutral = "11 vendor entities hold properties that closed vendor does not declare".to_string();
        let reasons = vec![named.clone(), hidden.clone()];
        let joined = reasons.join("; ");
        SchemaPlan {
            valid: true,
            breaking: true,
            changes: vec![ChangeImpact {
                op: "put_object_type".into(),
                target: "vendor".into(),
                breaking: true,
                reasons,
                ..Default::default()
            }],
            locked_violations: vec![LockViolation {
                section: "object_types".into(),
                name: "vendor".into(),
                change: "put_object_type vendor".into(),
                touch: locks::Touch::BreakingChange,
                reason: locks::breaking_reason(&joined),
                renamed_to: None,
                lock_reason: String::new(),
                locked_by: "ada".into(),
                overridden: false,
            }],
            risk_reasons: vec![breaking_risk("put_object_type vendor", &joined)],
            private_texts: vec![(named, neutral.clone()), (hidden, neutral)],
            ..Default::default()
        }
    }

    #[test]
    fn a_lock_reason_and_the_risk_quote_a_changes_neutral_reasons_whole() {
        let mut plan = plan_with_merging_counts();
        plan.neutralize();
        // "1 vendor ..." is also the end of "11 vendor ...": only whole
        // entries are swapped, so the count stays the kind's.
        let neutral = "11 vendor entities hold properties that closed vendor does not declare";
        assert_eq!(plan.changes[0].reasons, [neutral]);
        assert_eq!(plan.locked_violations[0].reason, format!("a breaking change to the locked definition: {neutral}"));
        assert_eq!(plan.risk_reasons, [format!("breaking: put_object_type vendor ({neutral})")]);
        // Where a rename moves the lock still follows the quote.
        let mut plan = plan_with_merging_counts();
        plan.locked_violations[0].reason.push_str(" (the locked definition is named supplier by then)");
        plan.neutralize();
        assert_eq!(
            plan.locked_violations[0].reason,
            format!(
                "a breaking change to the locked definition: {neutral} (the locked definition is named supplier by then)"
            )
        );
    }

    #[test]
    fn a_stored_refusal_leaves_out_the_data_a_plan_error_quotes() {
        let plan = SchemaPlan {
            valid: false,
            errors: vec![
                "migration does not validate: invalid: gadget.code must be one of a, b, got \"secret\"".into(),
                "cannot retype gadget:g1: device:g1 already exists".into(),
                "change 1 (put_object_type device): unknown property".into(),
            ],
            ..Default::default()
        };
        // The planner is told every detail...
        let own = plan.refusal().to_string();
        assert!(own.contains("secret") && own.contains("gadget:g1"), "{own}");
        // ...a record others read keeps what failed, and vocabulary errors as they are.
        assert_eq!(
            plan.stored_refusal().to_string(),
            "invalid: schema change rejected: migration does not validate (its error names stored data, which this \
             record leaves out); cannot retype an object: its new id already exists; change 1 (put_object_type \
             device): unknown property"
        );
    }

    #[test]
    fn stored_overrides_hold_only_overridden_violations_with_neutral_reasons() {
        // No lock overridden: the audit event records none.
        let plan = plan_with_merging_counts();
        assert!(plan.stored_overrides().is_empty());
        // An overridden lock is recorded with the neutral reason, and the
        // plan the committer is told keeps its own texts.
        let mut plan = plan_with_merging_counts();
        plan.locked_violations[0].overridden = true;
        let own = plan.locked_violations[0].reason.clone();
        let stored = plan.stored_overrides();
        let neutral = "11 vendor entities hold properties that closed vendor does not declare";
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].reason, format!("a breaking change to the locked definition: {neutral}"));
        assert_eq!(plan.locked_violations[0].reason, own);
        assert!(own.contains("color"), "{own}");
    }

    #[test]
    fn distinct_kinds_name_each_kind_once_in_the_order_its_first_object_comes() {
        let fixes: BTreeMap<Id, Fix> = BTreeMap::from([
            ("gadget:g".to_string(), Fix { delete: true, ..Default::default() }),
            ("person:y".to_string(), Fix { retype: Some("member".into()), ..Default::default() }),
        ]);
        let (del, moves) = (BTreeSet::new(), BTreeMap::new());
        let view = Projection::new(&fixes, &del, &moves);
        let objects: Vec<Entity> =
            ["vendor:a", "person:x", "vendor:b", "gadget:g", "person:y", "vendor:c"].into_iter().map(entity).collect();
        let refs: Vec<&Entity> = objects.iter().collect();
        // gadget:g is deleted, person:y is a member after the migration.
        assert_eq!(view.distinct_kinds(&refs), ["vendor", "person", "member"]);
    }
}
